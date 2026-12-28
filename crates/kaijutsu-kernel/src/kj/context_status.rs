//! `kj context status`: bounded multi-context status in one read-only call.
//!
//! Returns one compact row per target context: placement (`kernel` or `client`),
//! activity (`running`, `idle`, or `client-driven`), holds, pending and
//! answerable asks, context-window fill, last stop reason, and latest shell
//! receipt. Never prints env vars, transcripts, or command bodies.
//!
//! `--delta` compares against a stored per-caller baseline (or an explicit
//! `--since <cursor>` token) and prints only changed rows; the first delta
//! with no baseline returns a full snapshot tagged `[baseline]`. `--wait`
//! parks on the kernel's turn, ledger, block-status and membership signals
//! until a change at or above `--min-change` lands or `--timeout` fires.
//!
//! Baselines and cursors are in-memory and bounded. A cursor is an opaque
//! kernel-issued ID bound to a version, the caller context, the effective
//! ledger subject, and the normalized target scope; forged, expired,
//! foreign-caller, or wrong-scope tokens fail loudly. With `--json`, delta
//! output returns `{"cursor","baseline","unchanged","changed","rows"}`; on an
//! unchanged result `rows` reflects current state while `cursor` stays at the
//! older baseline. Without `--json`, delta output carries no `.data`; plain
//! status always does. `--wait` pins the canonical scope and effective subject
//! once at admission and re-reads status directly from those pinned IDs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_types::{ContentType, ContextId, PrincipalId};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::kernel::ContextStatusBinding;
use crate::kernel_db::{ContextPlacement, KernelDb};

use super::refs::{parse_context_ref, resolve_context_ref};
use super::{KjCaller, KjDispatcher, KjResult};

/// Upper bound on `--timeout`: one week. Larger values are rejected loudly
/// instead of letting an unchecked `Instant + Duration` overflow later.
const MAX_TIMEOUT_SECS: u64 = 7 * 24 * 3600;

/// How often a waiting status re-reads the snapshot when no signal arrived.
/// Covers state that has no flow event (e.g. fill snapshots written mid-turn).
/// Tests use a much longer interval so signal-driven wakes cannot hide behind
/// the fallback poll.
fn wait_poll() -> Duration {
    if cfg!(test) { Duration::from_secs(30) } else { Duration::from_secs(1) }
}

struct LastOp {
    operation_id: String,
    status: &'static str,
    age_secs: i64,
}

fn latest_operation(db: &KernelDb, context: ContextId, now_ms: i64) -> Result<Option<LastOp>, String> {
    let row: Option<(String, i64, Option<i64>, Option<String>, Option<String>)> = db
        .conn_for_ledger()
        .query_row(
            "SELECT operation_id, created_at, completed_at, ask_id, envelope_json
             FROM shell_operations
             WHERE context_id = ?1
             ORDER BY created_at DESC, operation_id DESC
             LIMIT 1",
            [context.as_bytes().as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| format!("shell operations: {e}"))?;
    let Some((operation_id, created_at, completed_at, ask_id, envelope_json)) = row else {
        return Ok(None);
    };
    let status = if completed_at.is_some() {
        let errored = envelope_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<kaijutsu_types::shell_envelope::ShellEnvelope>(s).ok())
            .is_some_and(|env| env.is_error());
        if errored { "error" } else { "done" }
    } else if ask_id.is_some() {
        "waiting"
    } else {
        "running"
    };
    let stamp = completed_at.unwrap_or(created_at);
    let age_secs = ((now_ms - stamp).max(0)) / 1000;
    Ok(Some(LastOp { operation_id, status, age_secs }))
}

fn format_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Parse `--timeout` seconds (`120`, `90s`, `20m`, `2h`, `7d`); 0 is allowed
/// so tests and scripts can ask for an immediate evaluation.
pub(super) fn parse_status_timeout(s: &str) -> Result<u64, String> {
    let bad = || {
        format!(
            "kj context status: invalid --timeout {s:?} — use an integer number of seconds, or \
             an integer followed by s, m, h, or d, e.g. 180, 90s, 20m, 2h, 7d, at most 7d"
        )
    };
    let too_long = || {
        format!(
            "kj context status: --timeout {s:?} is too large — waiting is bounded to \
             {MAX_TIMEOUT_SECS} seconds (7d)"
        )
    };
    if s.is_empty() {
        return Err(bad());
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let seconds = s.parse::<u64>().map_err(|_| bad())?;
        if seconds > MAX_TIMEOUT_SECS {
            return Err(too_long());
        }
        return Ok(seconds);
    }
    let digits = match s.strip_suffix('s') {
        Some(d) => d,
        None => {
            let ms = super::ledger::parse_since_duration_ms(s).map_err(|_| bad())?;
            if ms > (MAX_TIMEOUT_SECS as i64) * 1000 {
                return Err(too_long());
            }
            return Ok((ms / 1000) as u64);
        }
    };
    let seconds = digits.parse::<u64>().map_err(|_| bad())?;
    if seconds > MAX_TIMEOUT_SECS {
        return Err(too_long());
    }
    Ok(seconds)
}

/// Minimum change class accepted by `--min-change`. Ordering of severity is
/// Attention < Op < Fill < Any; each level includes the lower ones.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MinChange {
    Attention,
    Op,
    Fill(f64),
    Any,
}

impl MinChange {
    fn accepts(self, severity: Severity) -> bool {
        match self {
            Self::Attention => severity == Severity::Attention,
            Self::Op => severity <= Severity::Op,
            Self::Fill(_) => severity <= Severity::Fill,
            Self::Any => true,
        }
    }
}

fn parse_min_change(raw: Option<&str>) -> Result<MinChange, String> {
    match raw.unwrap_or("attention") {
        "attention" => Ok(MinChange::Attention),
        "op" => Ok(MinChange::Op),
        "fill" => Ok(MinChange::Fill(10.0)),
        "any" => Ok(MinChange::Any),
        other => match other.strip_prefix("fill:") {
            Some(threshold) => {
                let value: f64 = threshold.parse().map_err(|_| {
                    format!(
                        "kj context status: invalid --min-change {other:?} — use attention, op, \
                         fill, fill:N (percent), or any"
                    )
                })?;
                if !value.is_finite() || value <= 0.0 {
                    return Err(format!(
                        "kj context status: invalid --min-change {other:?} — the fill threshold \
                         must be a positive number of percent"
                    ));
                }
                Ok(MinChange::Fill(value))
            }
            None => Err(format!(
                "kj context status: invalid --min-change {other:?} — use attention, op, fill, \
                 fill:N (percent), or any"
            )),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Attention,
    Op,
    Fill,
    Any,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LastOpRow {
    operation_id: String,
    status: String,
    #[serde(default)]
    age_secs: i64,
}

/// One target's tracked status. `age_secs` is carried for display only and
/// excluded from every diff; all other fields are part of `any`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StatusRow {
    key: String,
    short_id: String,
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    context_id: Option<String>,
    #[serde(default)]
    ref_text: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    performer: Option<String>,
    #[serde(default)]
    placement: Option<String>,
    #[serde(default)]
    context_state: Option<String>,
    #[serde(default)]
    activity: Option<String>,
    #[serde(default)]
    turn_in_flight: bool,
    #[serde(default)]
    held: bool,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    pending_asks: usize,
    #[serde(default)]
    answerable_asks: usize,
    #[serde(default)]
    context_used_pct: Option<f64>,
    #[serde(default)]
    last_stop_reason: Option<String>,
    #[serde(default)]
    last_operation: Option<LastOpRow>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StatusSnapshot {
    rows: Vec<StatusRow>,
}

impl StatusSnapshot {
    fn had_error(&self) -> bool {
        self.rows.iter().any(|r| r.error.is_some())
    }
}

#[derive(Clone, Debug)]
struct FieldDiff {
    severity: Severity,
    text: String,
}

#[derive(Clone, Debug)]
struct ChangedEntry {
    key: String,
    short_id: String,
    name: String,
    error: Option<String>,
    diffs: Vec<String>,
}

struct ChangeResult {
    entries: Vec<ChangedEntry>,
    qualifying: bool,
}

impl ChangeResult {
    fn empty() -> Self {
        Self { entries: Vec::new(), qualifying: false }
    }
}

/// Canonical targets and effective subject resolved once at admission. The
/// wait loop re-reads status for these pinned IDs rather than re-resolving
/// mutable refs like `.supervisor` each pass.
struct TargetPlan {
    supervisor_id: Option<ContextId>,
    supervisor_label: String,
    supervisor_error: Option<(String, String)>,
    positional: Vec<Result<ContextId, (String, String)>>,
    subject: PrincipalId,
    subject_hex: String,
    scope: String,
    scope_ids: Vec<ContextId>,
}

impl TargetPlan {
    fn has_resolution_error(&self) -> bool {
        self.supervisor_error.is_some() || self.positional.iter().any(|t| t.is_err())
    }

    fn binding(&self, caller: &KjCaller) -> ContextStatusBinding {
        ContextStatusBinding {
            caller_context_id: caller.inv.context_id,
            subject: self.subject_hex.clone(),
            scope: self.scope.clone(),
            scope_ids: self.scope_ids.clone(),
        }
    }

    fn baseline_key(&self, caller: &KjCaller) -> String {
        baseline_key(caller.inv.context_id, &self.subject_hex, &self.scope)
    }
}

fn encode_snapshot(snapshot: &StatusSnapshot) -> String {
    serde_json::to_string(snapshot).expect("status snapshot serializes")
}

fn decode_snapshot(json: &str) -> Result<StatusSnapshot, String> {
    serde_json::from_str(json).map_err(|e| e.to_string())
}

fn baseline_key(caller_context_id: Option<ContextId>, subject: &str, scope: &str) -> String {
    format!(
        "caller={};subject={subject};scope={scope}",
        caller_context_id.map(|c| c.to_hex()).unwrap_or_else(|| "-".to_string())
    )
}

fn crossed_band(old: f64, new: f64, band: f64) -> bool {
    (old < band && new >= band) || (old >= band && new < band)
}

fn fmt_pct(value: Option<f64>) -> String {
    match value {
        Some(p) => format!("{p:.1}%"),
        None => "-".to_string(),
    }
}

fn dash(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("-")
}

/// Field-level changes from `old` to `new`. `age_secs` is intentionally not
/// compared: a ticking age is not a state transition.
fn diff_rows(old: &StatusRow, new: &StatusRow, fill_threshold: f64) -> Vec<FieldDiff> {
    let mut out = Vec::new();

    if old.error != new.error {
        let text = match (&old.error, &new.error) {
            (None, Some(e)) => format!("error:{e}"),
            (Some(_), None) => "error:cleared".to_string(),
            (Some(a), Some(b)) => format!("error:{a}->{b}"),
            (None, None) => unreachable!("error differs"),
        };
        out.push(FieldDiff { severity: Severity::Attention, text });
    }
    if old.activity != new.activity {
        out.push(FieldDiff {
            severity: Severity::Attention,
            text: format!("activity:{}->{}", dash(&old.activity), dash(&new.activity)),
        });
    }
    if old.last_stop_reason != new.last_stop_reason {
        let text = match (&old.last_stop_reason, &new.last_stop_reason) {
            (None, Some(n)) => format!("stop:{n}"),
            (Some(o), Some(n)) => format!("stop:{o}->{n}"),
            (Some(o), None) => format!("stop:{o}->-"),
            (None, None) => unreachable!("stop reason differs"),
        };
        out.push(FieldDiff { severity: Severity::Attention, text });
    }
    if old.pending_asks != new.pending_asks || old.answerable_asks != new.answerable_asks {
        let text = if old.pending_asks != new.pending_asks {
            format!("asks:{}->{}({})", old.pending_asks, new.pending_asks, new.answerable_asks)
        } else {
            format!("asks:{}({}->{})", new.pending_asks, old.answerable_asks, new.answerable_asks)
        };
        out.push(FieldDiff { severity: Severity::Attention, text });
    }
    if old.held != new.held {
        out.push(FieldDiff { severity: Severity::Attention, text: format!("held:{}->{}", old.held, new.held) });
    }
    if old.paused != new.paused {
        out.push(FieldDiff { severity: Severity::Attention, text: format!("paused:{}->{}", old.paused, new.paused) });
    }
    if old.context_state != new.context_state {
        out.push(FieldDiff {
            severity: Severity::Attention,
            text: format!("state:{}->{}", dash(&old.context_state), dash(&new.context_state)),
        });
    }

    let old_op = old.last_operation.as_ref();
    let new_op = new.last_operation.as_ref();
    if old_op.map(|o| o.operation_id.as_str()) != new_op.map(|o| o.operation_id.as_str())
        || old_op.map(|o| o.status.as_str()) != new_op.map(|o| o.status.as_str())
    {
        let entered_attention = matches!(new_op.map(|o| o.status.as_str()), Some("waiting" | "error"));
        let severity = if entered_attention { Severity::Attention } else { Severity::Op };
        let text = match new_op {
            None => "op:-".to_string(),
            Some(n) => {
                let short = n.operation_id.get(..8).unwrap_or(&n.operation_id);
                match old_op {
                    Some(o) if o.operation_id == n.operation_id && o.status != n.status => {
                        format!("op:{short}:{}->{}", o.status, n.status)
                    }
                    _ => format!("op:{short}:{}", n.status),
                }
            }
        };
        out.push(FieldDiff { severity, text });
    }

    if old.context_used_pct != new.context_used_pct {
        let severity = match (old.context_used_pct, new.context_used_pct) {
            (Some(o), Some(n)) => {
                if (n - o).abs() >= fill_threshold
                    || crossed_band(o, n, 75.0)
                    || crossed_band(o, n, 90.0)
                {
                    Severity::Fill
                } else {
                    Severity::Any
                }
            }
            _ => Severity::Fill,
        };
        out.push(FieldDiff {
            severity,
            text: format!(
                "fill:{}->{}",
                fmt_pct(old.context_used_pct),
                fmt_pct(new.context_used_pct)
            ),
        });
    }

    if old.label != new.label {
        out.push(FieldDiff {
            severity: Severity::Any,
            text: format!("label:{}->{}", dash(&old.label), dash(&new.label)),
        });
    }
    if old.performer != new.performer {
        out.push(FieldDiff {
            severity: Severity::Any,
            text: format!("performer:{}->{}", dash(&old.performer), dash(&new.performer)),
        });
    }
    if old.placement != new.placement {
        out.push(FieldDiff {
            severity: Severity::Any,
            text: format!("placement:{}->{}", dash(&old.placement), dash(&new.placement)),
        });
    }
    out
}

fn compare_snapshots(old: &StatusSnapshot, new: &StatusSnapshot, min: MinChange) -> ChangeResult {
    let fill_threshold = match min {
        MinChange::Fill(t) => t,
        _ => 10.0,
    };
    let mut result = ChangeResult::empty();
    let old_by_key: HashMap<&str, &StatusRow> =
        old.rows.iter().map(|r| (r.key.as_str(), r)).collect();
    let new_keys: HashSet<&str> = new.rows.iter().map(|r| r.key.as_str()).collect();

    for row in &new.rows {
        match old_by_key.get(row.key.as_str()) {
            None => {
                if min.accepts(Severity::Attention) {
                    result.qualifying = true;
                    result.entries.push(ChangedEntry {
                        key: row.key.clone(),
                        short_id: row.short_id.clone(),
                        name: row.name.clone(),
                        error: row.error.clone(),
                        diffs: vec!["added".to_string()],
                    });
                }
            }
            Some(old_row) => {
                let shown: Vec<String> = diff_rows(old_row, row, fill_threshold)
                    .into_iter()
                    .filter(|d| min.accepts(d.severity))
                    .map(|d| d.text)
                    .collect();
                if !shown.is_empty() {
                    result.qualifying = true;
                    result.entries.push(ChangedEntry {
                        key: row.key.clone(),
                        short_id: row.short_id.clone(),
                        name: row.name.clone(),
                        error: row.error.clone(),
                        diffs: shown,
                    });
                }
            }
        }
    }
    for old_row in &old.rows {
        if !new_keys.contains(old_row.key.as_str()) && min.accepts(Severity::Attention) {
            result.qualifying = true;
            result.entries.push(ChangedEntry {
                key: old_row.key.clone(),
                short_id: old_row.short_id.clone(),
                name: old_row.name.clone(),
                error: old_row.error.clone(),
                diffs: vec!["removed".to_string()],
            });
        }
    }
    result
}

fn row_line(row: &StatusRow, pct_precision: usize) -> String {
    if let Some(err) = &row.error {
        return format!("ERR  '{}': {err}", row.name);
    }
    let who = row.performer.as_deref().unwrap_or("-");
    let state = row.context_state.as_deref().unwrap_or("-");
    let activity = row.activity.as_deref().unwrap_or("-");
    let mut flags = Vec::new();
    if row.held {
        flags.push("held");
    }
    if row.paused {
        flags.push("paused");
    }
    let state_display = if flags.is_empty() {
        format!("{state}/{activity}")
    } else {
        format!("{state}/{activity}({})", flags.join(","))
    };
    let ask_display = format!("asks={}({})", row.pending_asks, row.answerable_asks);
    let pct_display = match row.context_used_pct {
        Some(p) => format!("fill={p:.precision$}%", precision = pct_precision),
        None => "fill=-".to_string(),
    };
    let stop_display = row.last_stop_reason.as_deref().unwrap_or("-");
    let op_display = match &row.last_operation {
        Some(op) => {
            let short_op = op.operation_id.get(..8).unwrap_or(&op.operation_id);
            format!("op={short_op}:{}:{}", op.status, format_age(op.age_secs))
        }
        None => "op=-".to_string(),
    };
    format!(
        "{}  {}  ({who})  {state_display}  {ask_display}  {pct_display}  stop={stop_display}  {op_display}",
        row.short_id, row.name
    )
}

fn render_full_snapshot(snapshot: &StatusSnapshot, pct_precision: usize, header: Option<&str>) -> String {
    let body = if snapshot.rows.is_empty() {
        "no contexts".to_string()
    } else {
        snapshot
            .rows
            .iter()
            .map(|r| row_line(r, pct_precision))
            .collect::<Vec<_>>()
            .join("\n")
    };
    match header {
        Some(h) => format!("{h}\n{body}"),
        None => body,
    }
}

#[derive(Default)]
struct Tally {
    count: usize,
    running: usize,
    idle: usize,
    client: usize,
    pending: usize,
    answerable: usize,
}

fn tally(snapshot: &StatusSnapshot, skip: &HashSet<&str>) -> Tally {
    let mut t = Tally::default();
    for row in &snapshot.rows {
        if skip.contains(row.key.as_str()) || row.error.is_some() {
            continue;
        }
        t.count += 1;
        match row.activity.as_deref() {
            Some("running") => t.running += 1,
            Some("idle") => t.idle += 1,
            Some("client-driven") => t.client += 1,
            _ => {}
        }
        t.pending += row.pending_asks;
        t.answerable += row.answerable_asks;
    }
    t
}

fn render_unchanged(snapshot: &StatusSnapshot, elapsed_secs: Option<u64>) -> String {
    let t = tally(snapshot, &HashSet::new());
    let mut body = format!("{} live: {} running, {} idle", t.count, t.running, t.idle);
    if t.client > 0 {
        body.push_str(&format!(", {} client-driven", t.client));
    }
    body.push_str(&format!(", asks={}({})", t.pending, t.answerable));
    match elapsed_secs {
        Some(secs) => format!("(unchanged after {secs}s; {body})"),
        None => format!("(unchanged; {body})"),
    }
}

fn render_changed(entries: &[ChangedEntry], current: &StatusSnapshot) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(entries.len() + 1);
    let changed_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
    for entry in entries {
        if let Some(err) = &entry.error {
            if entry.diffs.iter().any(|d| d == "removed") {
                lines.push(format!("ERR  '{}': removed", entry.name));
            } else if entry.diffs.iter().any(|d| d == "added") {
                lines.push(format!("ERR  '{}': {err}", entry.name));
            } else {
                lines.push(format!("ERR  '{}': {} ({err})", entry.name, entry.diffs.join("  ")));
            }
        } else {
            lines.push(format!("{}  {}  {}", entry.short_id, entry.name, entry.diffs.join("  ")));
        }
    }
    let t = tally(current, &changed_keys);
    if t.count > 0 {
        let mut body = format!("{} unchanged: {} running, {} idle", t.count, t.running, t.idle);
        if t.client > 0 {
            body.push_str(&format!(", {} client-driven", t.client));
        }
        lines.push(format!("({body})"));
    }
    lines.join("\n")
}

fn row_json(row: &StatusRow) -> serde_json::Value {
    if let Some(err) = &row.error {
        if let Some(raw) = &row.ref_text {
            return serde_json::json!({ "ref": raw, "error": err });
        }
        return serde_json::json!({ "context_id": row.context_id, "error": err });
    }
    serde_json::json!({
        "context_id": row.context_id,
        "short_id": row.short_id,
        "label": row.label,
        "performer": row.performer,
        "placement": row.placement,
        "context_state": row.context_state,
        "activity": row.activity,
        "turn_in_flight": row.turn_in_flight,
        "held": row.held,
        "paused": row.paused,
        "pending_asks": row.pending_asks,
        "answerable_asks": row.answerable_asks,
        "context_used_pct": row.context_used_pct,
        "last_stop_reason": row.last_stop_reason,
        "last_operation": row.last_operation.as_ref().map(|op| serde_json::json!({
            "operation_id": op.operation_id,
            "status": op.status,
            "age_secs": op.age_secs,
        })),
    })
}

fn delta_reply(
    message: String,
    cursor: &str,
    baseline: bool,
    unchanged: bool,
    changed: &[ChangedEntry],
    snapshot: &StatusSnapshot,
    json: bool,
) -> KjResult {
    let data = if json {
        Some(serde_json::json!({
            "cursor": cursor,
            "baseline": baseline,
            "unchanged": unchanged,
            "changed": changed.iter().map(|e| serde_json::json!({
                "key": e.key,
                "short_id": e.short_id,
                "label": e.name,
                "changes": e.diffs,
            })).collect::<Vec<_>>(),
            "rows": snapshot.rows.iter().map(row_json).collect::<Vec<_>>(),
        }))
    } else {
        None
    };
    KjResult::Ok { message, content_type: ContentType::Plain, ephemeral: false, data }
}

fn error_row(
    key: String,
    short_id: String,
    name: String,
    context_id: Option<String>,
    ref_text: Option<String>,
    error: String,
) -> StatusRow {
    StatusRow {
        key,
        short_id,
        name,
        label: None,
        context_id,
        ref_text,
        error: Some(error),
        performer: None,
        placement: None,
        context_state: None,
        activity: None,
        turn_in_flight: false,
        held: false,
        paused: false,
        pending_asks: 0,
        answerable_asks: 0,
        context_used_pct: None,
        last_stop_reason: None,
        last_operation: None,
    }
}

impl KjDispatcher {
    fn resolve_status_plan(
        &self,
        contexts: &[String],
        supervisor: Option<&str>,
        caller: &KjCaller,
    ) -> Result<TargetPlan, String> {
        let db = self.kernel_db().lock();
        let mut supervisor_id: Option<ContextId> = None;
        let mut supervisor_label = String::new();
        let mut supervisor_error: Option<(String, String)> = None;
        if let Some(supervisor_ref) = supervisor {
            supervisor_label = supervisor_ref.to_string();
            let parsed = parse_context_ref(supervisor_ref);
            match resolve_context_ref(&parsed, caller, &db) {
                Ok(id) => supervisor_id = Some(id),
                Err(e) => supervisor_error = Some((supervisor_ref.to_string(), e)),
            }
        }

        let mut positional: Vec<Result<ContextId, (String, String)>> = Vec::new();
        let mut canonical_positional: Vec<ContextId> = Vec::new();
        let mut seen: HashSet<ContextId> = HashSet::new();
        if contexts.is_empty() && supervisor.is_none() {
            match caller.inv.context_id {
                Some(id) => {
                    canonical_positional.push(id);
                    if seen.insert(id) {
                        positional.push(Ok(id));
                    }
                }
                None => positional.push(Err((".".to_string(), "no current context".to_string()))),
            }
        } else {
            for raw in contexts {
                let parsed = parse_context_ref(raw);
                match resolve_context_ref(&parsed, caller, &db) {
                    Ok(id) => {
                        canonical_positional.push(id);
                        if seen.insert(id) {
                            positional.push(Ok(id));
                        }
                    }
                    Err(e) => positional.push(Err((raw.clone(), e))),
                }
            }
        }

        let subject = super::ledger::filter_subject(&db, caller);
        let mut sorted_positional = canonical_positional;
        sorted_positional.sort_by_key(|id| id.to_hex());
        sorted_positional.dedup();
        let mut scope_parts = Vec::new();
        if let Some(supervisor_id) = supervisor_id {
            scope_parts.push(format!("sup:{}", supervisor_id.to_hex()));
        }
        if supervisor.is_none() || !sorted_positional.is_empty() {
            scope_parts.push(format!(
                "ctx:{}",
                sorted_positional.iter().map(|id| id.to_hex()).collect::<Vec<_>>().join(",")
            ));
        }
        let scope = scope_parts.join(";");
        let mut scope_ids = sorted_positional;
        if let Some(supervisor_id) = supervisor_id
            && !scope_ids.contains(&supervisor_id)
        {
            scope_ids.push(supervisor_id);
        }
        scope_ids.sort_by_key(|id| id.to_hex());

        Ok(TargetPlan {
            supervisor_id,
            supervisor_label,
            supervisor_error,
            positional,
            subject,
            subject_hex: subject.to_hex(),
            scope,
            scope_ids,
        })
    }

    fn collect_plan_snapshot(
        &self,
        plan: &TargetPlan,
        caller: &KjCaller,
    ) -> Result<StatusSnapshot, String> {
        let now_ms = kaijutsu_types::now_millis() as i64;
        let db = self.kernel_db().lock();
        let subject = super::ledger::filter_subject(&db, caller);
        if subject != plan.subject {
            return Err(
                "the caller's effective subject changed while waiting; run \
                 `kj context status --delta` for a fresh baseline"
                    .to_string(),
            );
        }

        let mut targets: Vec<Result<ContextId, (String, String)>> = Vec::new();
        let mut seen: HashSet<ContextId> = HashSet::new();
        if let Some((raw, error)) = &plan.supervisor_error {
            targets.push(Err((raw.clone(), error.clone())));
        }
        if let Some(supervisor_id) = plan.supervisor_id {
            let owner_user_key = self
                .kernel()
                .session_holds_user_key(caller.inv.session_id)
                .then_some(caller.inv.principal_id);
            match db.list_actors(supervisor_id) {
                Ok(actors) => {
                    for a in actors {
                        let visible = match db.isolated_context_owner(a.context_id) {
                            Ok(None) => true,
                            Ok(Some(owner)) => owner_user_key == Some(owner),
                            Err(_) => false,
                        };
                        if visible && seen.insert(a.context_id) {
                            targets.push(Ok(a.context_id));
                        }
                    }
                }
                Err(e) => targets.push(Err((
                    plan.supervisor_label.clone(),
                    e.to_string(),
                ))),
            }
        }
        for target in &plan.positional {
            match target {
                Ok(id) => {
                    if seen.insert(*id) {
                        targets.push(Ok(*id));
                    }
                }
                Err((raw, error)) => targets.push(Err((raw.clone(), error.clone()))),
            }
        }

        // Pull pending asks once for the whole batch and count per context,
        // separating total pending asks from asks this caller can answer.
        let caller_is_root = db
            .get_character(subject)
            .ok()
            .flatten()
            .is_some_and(|c| c.is_live_root());
        let mut pending_by_ctx: HashMap<ContextId, (usize, usize)> = HashMap::new();
        let ask_filter = kaijutsu_types::AskFilter {
            view: kaijutsu_types::AskView::Queue,
            status: None,
            origin: None,
            since_ms: None,
            limit: None,
        };
        match crate::ledger_view::list_asks(&db, &ask_filter) {
            Ok(listing) => {
                for ask in listing.asks {
                    let Some(ctx_id) = ask.context_id else {
                        continue;
                    };
                    let self_authored = ask.performer.as_ref().map(|p| p.id) == Some(subject);
                    let answerable = !self_authored
                        && (caller_is_root
                            || ask.reviewer.as_ref().map(|p| p.id) == Some(subject)
                            || ask.reviewer.is_none()
                            || ask.lineage_root.as_ref().map(|p| p.id) == Some(subject));
                    let entry = pending_by_ctx.entry(ctx_id).or_insert((0, 0));
                    entry.0 += 1;
                    if answerable {
                        entry.1 += 1;
                    }
                }
            }
            Err(e) => return Err(format!("could not read pending asks: {e}")),
        }

        let mut rows: Vec<StatusRow> = Vec::with_capacity(targets.len());
        for target in targets {
            match target {
                Err((raw, error)) => {
                    rows.push(error_row(
                        format!("err:{raw}"),
                        raw.clone(),
                        raw.clone(),
                        None,
                        Some(raw),
                        error,
                    ));
                }
                Ok(id) => {
                    let id_hex = id.to_hex();
                    let row = match db.get_context(id) {
                        Ok(Some(row)) => row,
                        Ok(None) => {
                            let err = format!("context '{}' not found", id.short());
                            rows.push(error_row(
                                format!("ctx:{id_hex}"),
                                id.short(),
                                id.short(),
                                Some(id_hex),
                                None,
                                err,
                            ));
                            continue;
                        }
                        Err(e) => {
                            rows.push(error_row(
                                format!("ctx:{id_hex}"),
                                id.short(),
                                id.short(),
                                Some(id_hex),
                                None,
                                e.to_string(),
                            ));
                            continue;
                        }
                    };
                    let placement = match db.context_placement(id) {
                        Ok(p) => p,
                        Err(e) => {
                            rows.push(error_row(
                                format!("ctx:{id_hex}"),
                                id.short(),
                                id.short(),
                                Some(id_hex),
                                None,
                                e.to_string(),
                            ));
                            continue;
                        }
                    };
                    let performer = row.performer.map(|p| db.name_for(p));
                    let state = format!("{:?}", row.context_state).to_lowercase();
                    let held = db.last_turn_was_refused(id).unwrap_or(false);
                    let paused = row.paused_at.is_some();
                    let turn_in_flight = self.kernel().turn_in_flight(id);
                    // A client-driven context with an attached sidecar reports
                    // `running` / `idle`; without one it runs no kernel turn.
                    let activity = match placement {
                        ContextPlacement::Client if turn_in_flight => "running",
                        ContextPlacement::Client if self.kernel().sidecars().is_attached(id) => "idle",
                        ContextPlacement::Client => "client-driven",
                        ContextPlacement::Kernel if turn_in_flight => "running",
                        ContextPlacement::Kernel => "idle",
                    };
                    let last_stop = db
                        .last_conversation_turn(id)
                        .ok()
                        .flatten()
                        .and_then(|t| t.stop_reason);
                    let (pending_asks, answerable_asks) =
                        pending_by_ctx.get(&id).copied().unwrap_or((0, 0));

                    let usage = db.get_context_usage(id).ok().flatten();
                    let used_pct = usage.as_ref().and_then(|u| {
                        let bound = crate::model_resolution::context_model(&db, id).ok()?;
                        let window = match bound {
                            crate::model_resolution::ContextModelLookup::Model(m)
                                if m.backend == u.provider && m.model == u.model =>
                            {
                                m.context_window
                            }
                            _ => None,
                        };
                        crate::kernel_db::context_used_pct(u, window)
                    });

                    let last_op = latest_operation(&db, id, now_ms).ok().flatten();
                    let name = row.label.clone().unwrap_or_else(|| id.short());
                    rows.push(StatusRow {
                        key: format!("ctx:{id_hex}"),
                        short_id: id.short(),
                        name,
                        label: row.label,
                        context_id: Some(id_hex),
                        ref_text: None,
                        error: None,
                        performer,
                        placement: Some(placement.as_str().to_string()),
                        context_state: Some(state),
                        activity: Some(activity.to_string()),
                        turn_in_flight,
                        held,
                        paused,
                        pending_asks,
                        answerable_asks,
                        context_used_pct: used_pct,
                        last_stop_reason: last_stop,
                        last_operation: last_op.map(|op| LastOpRow {
                            operation_id: op.operation_id,
                            status: op.status.to_string(),
                            age_secs: op.age_secs,
                        }),
                    });
                }
            }
        }

        Ok(StatusSnapshot { rows })
    }

    fn checked_plan_snapshot(
        &self,
        plan: &TargetPlan,
        caller: &KjCaller,
    ) -> Result<StatusSnapshot, KjResult> {
        let snapshot = match self.collect_plan_snapshot(plan, caller) {
            Ok(snapshot) => snapshot,
            Err(e) => return Err(KjResult::Err(format!("kj context status: {e}"))),
        };
        if snapshot.had_error() {
            return Err(KjResult::Err(render_full_snapshot(&snapshot, 0, None)));
        }
        Ok(snapshot)
    }

    fn status_cursor_for_snapshot(
        &self,
        stateful: bool,
        key: &str,
        baseline_cursor: &str,
        binding: &ContextStatusBinding,
        snapshot: &StatusSnapshot,
    ) -> String {
        let json = encode_snapshot(snapshot);
        if stateful {
            self.kernel()
                .advance_context_status_baseline(key, baseline_cursor, binding.clone(), json.clone())
                .unwrap_or_else(|| self.kernel().issue_context_status_cursor(binding.clone(), json))
        } else {
            self.kernel().issue_context_status_cursor(binding.clone(), json)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn context_status(
        &self,
        contexts: &[String],
        supervisor: Option<&str>,
        delta: bool,
        since: Option<&str>,
        wait: bool,
        timeout_secs: u64,
        min_change: Option<&str>,
        json: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let min = match parse_min_change(min_change) {
            Ok(m) => m,
            Err(e) => return KjResult::Err(e),
        };
        let delta_mode = delta || since.is_some() || wait;
        if delta_mode && supervisor.is_some() && !contexts.is_empty() {
            return KjResult::Err(
                "kj context status: --delta/--since/--wait with --supervisor does not accept \
                 positional contexts; name either the supervisor or the contexts"
                    .to_string(),
            );
        }

        // Resolve and pin the canonical scope and effective subject once at
        // admission. The wait loop re-reads status from this pinned plan
        // instead of re-resolving mutable refs like `.supervisor`.
        let plan = match self.resolve_status_plan(contexts, supervisor, caller) {
            Ok(plan) => plan,
            Err(e) => return KjResult::Err(format!("kj context status: {e}")),
        };
        if plan.has_resolution_error() {
            let snapshot = match self.collect_plan_snapshot(&plan, caller) {
                Ok(snapshot) => snapshot,
                Err(e) => return KjResult::Err(format!("kj context status: {e}")),
            };
            return KjResult::Err(render_full_snapshot(&snapshot, 0, None));
        }
        let binding = plan.binding(caller);
        let key = plan.baseline_key(caller);

        if !delta_mode {
            let snapshot = match self.checked_plan_snapshot(&plan, caller) {
                Ok(snapshot) => snapshot,
                Err(result) => return result,
            };
            let body = render_full_snapshot(&snapshot, 0, None);
            // A plain full snapshot records a baseline for the caller's next
            // `--delta` (the documented baseline-then-watch workflow).
            self.kernel()
                .store_context_status_baseline(key, binding, encode_snapshot(&snapshot));
            let rows_json: Vec<serde_json::Value> = snapshot.rows.iter().map(row_json).collect();
            return KjResult::Ok {
                message: body,
                content_type: ContentType::Plain,
                ephemeral: false,
                data: Some(serde_json::Value::Array(rows_json)),
            };
        }

        let stateful = since.is_none();
        let mut current_for_delta: Option<StatusSnapshot> = None;
        let (baseline, baseline_cursor) = if let Some(token) = since {
            let (baseline_json, cursor) =
                match self.kernel().validate_context_status_cursor(token, &binding) {
                    Ok(found) => found,
                    Err(reason) => {
                        return KjResult::Err(format!("kj context status: --since cursor {reason}"));
                    }
                };
            let baseline = match decode_snapshot(&baseline_json) {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    return KjResult::Err(
                        "kj context status: stored cursor snapshot is unreadable; run \
                         `kj context status --delta` for a fresh baseline"
                            .to_string(),
                    );
                }
            };
            // Sample current AFTER reading/validating the baseline so a stale
            // snapshot can never be compared against a newer baseline.
            if !wait {
                match self.checked_plan_snapshot(&plan, caller) {
                    Ok(current) => current_for_delta = Some(current),
                    Err(result) => return result,
                }
            }
            (baseline, cursor)
        } else {
            match self.kernel().context_status_baseline(&key) {
                Some((baseline_json, cursor)) => {
                    let baseline = match decode_snapshot(&baseline_json) {
                        Ok(snapshot) => snapshot,
                        Err(_) => {
                            // Corrupt/obsolete in-memory baseline: resample after
                            // reading and replace, reporting `[baseline]`.
                            let current = match self.checked_plan_snapshot(&plan, caller) {
                                Ok(current) => current,
                                Err(result) => return result,
                            };
                            let cursor = self.kernel().store_context_status_baseline(
                                key.clone(),
                                binding.clone(),
                                encode_snapshot(&current),
                            );
                            let body = render_full_snapshot(&current, 1, Some("[baseline]"));
                            return delta_reply(
                                body, &cursor, true, false, &[], &current, json,
                            );
                        }
                    };
                    if !wait {
                        match self.checked_plan_snapshot(&plan, caller) {
                            Ok(current) => current_for_delta = Some(current),
                            Err(result) => return result,
                        }
                    }
                    (baseline, cursor)
                }
                None => {
                    let current = match self.checked_plan_snapshot(&plan, caller) {
                        Ok(current) => current,
                        Err(result) => return result,
                    };
                    match self.kernel().insert_context_status_baseline_if_absent(
                        key.clone(),
                        binding.clone(),
                        encode_snapshot(&current),
                    ) {
                        Some(cursor) => {
                            let body =
                                render_full_snapshot(&current, 1, Some("[baseline]"));
                            return delta_reply(
                                body, &cursor, true, false, &[], &current, json,
                            );
                        }
                        None => {
                            // Another call inserted first; reload that baseline
                            // before sampling fresh current state.
                            let Some((baseline_json, cursor)) =
                                self.kernel().context_status_baseline(&key)
                            else {
                                return KjResult::Err(
                                    "kj context status: baseline raced and vanished; retry"
                                        .to_string(),
                                );
                            };
                            let baseline = match decode_snapshot(&baseline_json) {
                                Ok(snapshot) => snapshot,
                                Err(_) => {
                                    return KjResult::Err(
                                        "kj context status: stored baseline snapshot is unreadable; \
                                         run `kj context status --delta` for a fresh baseline"
                                            .to_string(),
                                    );
                                }
                            };
                            if !wait {
                                match self.checked_plan_snapshot(&plan, caller) {
                                    Ok(current) => current_for_delta = Some(current),
                                    Err(result) => return result,
                                }
                            }
                            (baseline, cursor)
                        }
                    }
                }
            }
        };

        if !wait {
            let current = match current_for_delta {
                Some(current) => current,
                None => match self.checked_plan_snapshot(&plan, caller) {
                    Ok(current) => current,
                    Err(result) => return result,
                },
            };
            let cmp = compare_snapshots(&baseline, &current, min);
            if cmp.qualifying {
                let cursor = self.status_cursor_for_snapshot(
                    stateful,
                    &key,
                    &baseline_cursor,
                    &binding,
                    &current,
                );
                let body = render_changed(&cmp.entries, &current);
                return delta_reply(body, &cursor, false, false, &cmp.entries, &current, json);
            }
            let body = render_unchanged(&current, None);
            // On an unchanged result the rows describe CURRENT state while
            // the returned cursor stays at the older baseline.
            return delta_reply(body, &baseline_cursor, false, true, &[], &current, json);
        }

        // Wait mode: subscribe before the first read so a change between read
        // and park cannot be lost (the buses have no catch-up). Turn and block
        // events are filtered to contexts in scope so unrelated global busy
        // traffic does not force rescans.
        let watched: Arc<parking_lot::RwLock<HashSet<ContextId>>> =
            Arc::new(parking_lot::RwLock::new(HashSet::new()));
        {
            let mut set = watched.write();
            for row in baseline.rows.iter() {
                if let Some(id) = row
                    .context_id
                    .as_deref()
                    .and_then(|hex| ContextId::parse(hex).ok())
                {
                    set.insert(id);
                }
            }
        }
        let watched_turn = Arc::clone(&watched);
        let mut turn_sub = self.kernel().turn_flows().subscribe_filtered("turn.*", move |event| {
            watched_turn.read().contains(&event.context_id())
        });
        let watched_block = Arc::clone(&watched);
        let mut block_sub = self
            .kernel()
            .block_flows()
            .subscribe_filtered("block.status", move |event| {
                watched_block.read().contains(&event.context_id())
            });
        let mut ledger_sub = self.kernel().ledger_flows().subscribe("ledger.changed");
        let mut membership = self.kernel().subscribe_context_membership();
        let mut turn_open = true;
        let mut ledger_open = true;
        let mut block_open = true;
        let started = Instant::now();
        let Some(deadline) = started.checked_add(Duration::from_secs(timeout_secs)) else {
            return KjResult::Err(format!(
                "kj context status: --timeout {timeout_secs} is too large — waiting is bounded to \
                 {MAX_TIMEOUT_SECS} seconds (7d)"
            ));
        };

        loop {
            #[cfg(test)]
            self.kernel().note_context_status_rescan();
            let current = match self.checked_plan_snapshot(&plan, caller) {
                Ok(current) => current,
                Err(result) => return result,
            };
            {
                let mut set = watched.write();
                for row in current.rows.iter() {
                    if let Some(id) = row
                        .context_id
                        .as_deref()
                        .and_then(|hex| ContextId::parse(hex).ok())
                    {
                        set.insert(id);
                    }
                }
            }
            let cmp = compare_snapshots(&baseline, &current, min);
            if cmp.qualifying {
                let cursor = self.status_cursor_for_snapshot(
                    stateful,
                    &key,
                    &baseline_cursor,
                    &binding,
                    &current,
                );
                let body = render_changed(&cmp.entries, &current);
                return delta_reply(body, &cursor, false, false, &cmp.entries, &current, json);
            }
            let now = Instant::now();
            if now >= deadline {
                let elapsed = started.elapsed().as_secs();
                let body = render_unchanged(&current, Some(elapsed));
                // On an unchanged timeout the rows describe CURRENT state
                // while the returned cursor stays at the older baseline.
                return delta_reply(body, &baseline_cursor, false, true, &[], &current, json);
            }
            let remaining = deadline.saturating_duration_since(now).min(wait_poll());
            tokio::select! {
                _ = caller.cancel.cancelled() => {
                    return KjResult::Err("kj context status: cancelled".to_string());
                }
                _ = tokio::time::sleep(remaining) => {}
                msg = turn_sub.recv(), if turn_open => {
                    if msg.is_none() {
                        turn_open = false;
                    }
                }
                msg = ledger_sub.recv(), if ledger_open => {
                    if msg.is_none() {
                        ledger_open = false;
                    }
                }
                msg = block_sub.recv(), if block_open => {
                    if msg.is_none() {
                        block_open = false;
                    }
                }
                changed = membership.changed() => {
                    // A closed watch sender only means no further membership
                    // notifications; the deadline poll still runs.
                    let _ = changed;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::{
        perform_with_rc_dir, register_context, test_caller, test_dispatcher_persistent,
    };
    use crate::kj::{KjCaller, KjDispatcher, KjResult};
    use kaijutsu_types::{BlockId, ContextId, PrincipalId};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::kj::test_helpers::s;
    use crate::kj::test_helpers::character_row;

    fn row(activity: &str) -> StatusRow {
        StatusRow {
            key: "ctx:1".into(),
            short_id: "1".into(),
            name: "worker".into(),
            label: Some("worker".into()),
            context_id: Some("01".into()),
            ref_text: None,
            error: None,
            performer: Some("actor".into()),
            placement: Some("kernel".into()),
            context_state: Some("live".into()),
            activity: Some(activity.into()),
            turn_in_flight: activity == "running",
            held: false,
            paused: false,
            pending_asks: 0,
            answerable_asks: 0,
            context_used_pct: Some(50.0),
            last_stop_reason: None,
            last_operation: None,
        }
    }

    fn snapshot(rows: Vec<StatusRow>) -> StatusSnapshot {
        StatusSnapshot { rows }
    }

    fn qualifies(old: &StatusRow, new: &StatusRow, min: MinChange) -> bool {
        compare_snapshots(&snapshot(vec![old.clone()]), &snapshot(vec![new.clone()]), min).qualifying
    }

    #[test]
    fn age_secs_is_noise_even_for_min_change_any() {
        let old = StatusRow {
            last_operation: Some(LastOpRow {
                operation_id: "01a2aea6deadbeef".into(),
                status: "running".into(),
                age_secs: 1,
            }),
            ..row("running")
        };
        let new = StatusRow {
            last_operation: Some(LastOpRow {
                operation_id: "01a2aea6deadbeef".into(),
                status: "running".into(),
                age_secs: 97,
            }),
            ..row("running")
        };
        assert!(diff_rows(&old, &new, 10.0).is_empty());
        assert!(!qualifies(&old, &new, MinChange::Any));
        assert!(!qualifies(&old, &new, MinChange::Attention));
    }

    #[test]
    fn min_change_levels_order_attention_op_fill_any() {
        // Fill jitter smaller than the threshold only qualifies for --any.
        let base = row("idle");
        let jitter = StatusRow { context_used_pct: Some(50.5), ..row("idle") };
        assert!(!qualifies(&base, &jitter, MinChange::Attention));
        assert!(!qualifies(&base, &jitter, MinChange::Op));
        assert!(!qualifies(&base, &jitter, MinChange::Fill(10.0)));
        assert!(qualifies(&base, &jitter, MinChange::Any));

        // A 10-point fill step qualifies for fill.
        let stepped = StatusRow { context_used_pct: Some(60.0), ..row("idle") };
        assert!(!qualifies(&base, &stepped, MinChange::Op));
        assert!(qualifies(&base, &stepped, MinChange::Fill(10.0)));
        assert!(qualifies(&base, &stepped, MinChange::Any));

        // Crossing the 75/90 warning bands qualifies even with a small step.
        let below = StatusRow { context_used_pct: Some(74.0), ..row("idle") };
        let above = StatusRow { context_used_pct: Some(76.0), ..row("idle") };
        assert!(qualifies(&below, &above, MinChange::Fill(10.0)));
        let high_below = StatusRow { context_used_pct: Some(89.0), ..row("idle") };
        let high_above = StatusRow { context_used_pct: Some(91.0), ..row("idle") };
        assert!(qualifies(&high_below, &high_above, MinChange::Fill(10.0)));

        // A plain running -> done operation transition qualifies for op but not attention.
        let running = StatusRow {
            last_operation: Some(LastOpRow { operation_id: "01a2aea6deadbeef".into(), status: "running".into(), age_secs: 0 }),
            ..row("running")
        };
        let done = StatusRow {
            last_operation: Some(LastOpRow { operation_id: "01a2aea6deadbeef".into(), status: "done".into(), age_secs: 0 }),
            ..row("running")
        };
        assert!(!qualifies(&running, &done, MinChange::Attention));
        assert!(qualifies(&running, &done, MinChange::Op));
        assert!(qualifies(&running, &done, MinChange::Fill(10.0)));

        // Entering waiting is an attention-level op transition.
        let waiting = StatusRow {
            last_operation: Some(LastOpRow { operation_id: "01a2aea6deadbeef".into(), status: "waiting".into(), age_secs: 0 }),
            ..row("running")
        };
        assert!(qualifies(&running, &waiting, MinChange::Attention));
        assert!(qualifies(&running, &waiting, MinChange::Op));

        // Activity and asks are attention changes; a label change only qualifies for any.
        assert!(qualifies(&base, &row("running"), MinChange::Attention));
        let asked = StatusRow { pending_asks: 1, answerable_asks: 1, ..row("idle") };
        assert!(qualifies(&base, &asked, MinChange::Attention));
        let renamed = StatusRow { label: Some("renamed".into()), name: "renamed".into(), ..row("idle") };
        assert!(!qualifies(&base, &renamed, MinChange::Attention));
        assert!(!qualifies(&base, &renamed, MinChange::Op));
        assert!(!qualifies(&base, &renamed, MinChange::Fill(10.0)));
        assert!(qualifies(&base, &renamed, MinChange::Any));
    }

    #[test]
    fn min_change_parser_accepts_the_closed_set() {
        assert_eq!(parse_min_change(None), Ok(MinChange::Attention));
        assert_eq!(parse_min_change(Some("attention")), Ok(MinChange::Attention));
        assert_eq!(parse_min_change(Some("op")), Ok(MinChange::Op));
        assert_eq!(parse_min_change(Some("fill")), Ok(MinChange::Fill(10.0)));
        assert_eq!(parse_min_change(Some("fill:2.5")), Ok(MinChange::Fill(2.5)));
        assert_eq!(parse_min_change(Some("any")), Ok(MinChange::Any));
        assert!(parse_min_change(Some("fill:0")).is_err());
        assert!(parse_min_change(Some("sometimes")).is_err());
    }

    #[test]
    fn snapshot_round_trips_and_ignores_age_secs() {
        let original = snapshot(vec![row("idle")]);
        let json = encode_snapshot(&original);
        let decoded = decode_snapshot(&json).expect("snapshot decodes");
        assert_eq!(decoded.rows.len(), 1);
        assert_eq!(decoded.rows[0].short_id, "1");
        assert_eq!(decoded.rows[0].activity.as_deref(), Some("idle"));
        assert!(decode_snapshot("not-a-snapshot").is_err());
    }

    #[test]
    fn status_timeout_accepts_wait_grammar_and_rejects_overflow() {
        assert_eq!(parse_status_timeout("0"), Ok(0));
        assert_eq!(parse_status_timeout("120"), Ok(120));
        assert_eq!(parse_status_timeout("90s"), Ok(90));
        assert_eq!(parse_status_timeout("20m"), Ok(1200));
        assert_eq!(parse_status_timeout("2h"), Ok(7200));
        assert_eq!(parse_status_timeout("7d"), Ok(604800));
        assert!(parse_status_timeout("").is_err());
        assert!(parse_status_timeout("soon").is_err());
        assert!(parse_status_timeout("604801").is_err());
        assert!(parse_status_timeout("8d").is_err());
        assert!(parse_status_timeout("999999999999999999999999").is_err());
    }

    /// Supervisor + one actor, with `caller` joined to the supervisor context
    /// and the actor answering to it.
    fn fixture(d: &KjDispatcher) -> (ContextId, ContextId, KjCaller) {
        let mut caller = test_caller();
        let lead = register_context(d, Some("lead"), None, caller.inv.principal_id);
        caller.inv.context_id = Some(lead);
        d.kernel_db()
            .lock()
            .assign_stand_in_character(lead, caller.inv.principal_id)
            .unwrap();
        let worker = register_context(d, Some("worker-a"), Some(lead), caller.inv.principal_id);
        d.kernel_db()
            .lock()
            .assign_stand_in_character(worker, PrincipalId::new())
            .unwrap();
        (lead, worker, caller)
    }

    fn create_pending_ask(d: &KjDispatcher, context: ContextId, reviewer: PrincipalId) -> String {
        let seed = approval_ledger::types::NewAsk {
            context_id: context.as_bytes().to_vec(),
            actor_id: PrincipalId::new().as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: PrincipalId::new().as_bytes().to_vec(),
            origin: approval_ledger::types::Origin::ShellGate,
            instance: Some("test".into()),
            tool: Some("shell_write".into()),
            hook_id: None,
            description: "needs approval".into(),
            statements: vec![approval_ledger::types::NewPlanStatement {
                statement_digest: "digest".into(),
                rendered: "rm -rf /tmp/x".into(),
                statement_kind: "command".into(),
                commands: vec![],
                vars: vec![],
            }],
            authorized_label: Some("target".into()),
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
        let request_id = {
            let db = d.kernel_db().lock();
            approval_ledger::ask::create_ask(db.conn_for_ledger(), &seed).unwrap()
        };
        crate::kj::gate::announce_ledger_change(d.kernel_db(), d.kernel().ledger_flows());
        request_id
    }

    async fn await_turn_subscriber(d: &KjDispatcher, before: usize) {
        for _ in 0..1000 {
            if d.kernel().turn_flows().topic_subscribers("turn.completed") > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("kj context status --wait never subscribed to turn.completed");
    }

    fn data_of(result: &KjResult) -> &serde_json::Value {
        match result {
            KjResult::Ok { data: Some(data), .. } => data,
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn first_delta_without_baseline_falls_back_and_next_delta_is_unchanged() {
        let d = test_dispatcher_persistent().await;
        let (_lead, worker, caller) = fixture(&d);

        let first = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(first.is_ok(), "{}", first.message());
        assert!(first.message().starts_with("[baseline]"), "{}", first.message());
        assert!(first.message().contains("worker-a"), "{}", first.message());
        assert!(first.message().contains(&worker.short()), "{}", first.message());
        // --delta carries no `.data` unless --json is passed.
        assert!(matches!(first, KjResult::Ok { data: None, .. }), "{first:?}");

        let second = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(second.is_ok(), "{}", second.message());
        assert!(second.message().starts_with("(unchanged"), "{}", second.message());
        assert!(second.message().contains("live:"), "{}", second.message());
        assert!(!second.message().contains('\n'), "single line: {}", second.message());
        assert!(matches!(second, KjResult::Ok { data: None, .. }), "{second:?}");
    }

    #[tokio::test]
    async fn delta_json_returns_a_usable_since_cursor() {
        let d = test_dispatcher_persistent().await;
        let (_lead, worker, caller) = fixture(&d);

        let baseline = d
            .dispatch(
                &[s("context"), s("status"), s("--supervisor"), s("."), s("--delta"), s("--json")],
                &caller,
            )
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().starts_with("[baseline]"), "{}", baseline.message());
        let cursor = data_of(&baseline)["cursor"]
            .as_str()
            .expect("json delta carries a cursor")
            .to_string();
        assert_eq!(data_of(&baseline)["baseline"], true);

        // An ask is an attention-level change; --since compares against the
        // explicit cursor even though --delta stored its own baseline.
        create_pending_ask(&d, worker, caller.inv.actor_id);
        let changed = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--since"), cursor, s("--json"),
                ],
                &caller,
            )
            .await;
        assert!(changed.is_ok(), "{}", changed.message());
        assert!(changed.message().contains("worker-a"), "{}", changed.message());
        assert!(changed.message().contains("asks:0->1(1)"), "{}", changed.message());
        assert!(!changed.message().contains("[baseline]"), "{}", changed.message());
        let next_cursor = data_of(&changed)["cursor"].as_str().expect("cursor");
        let old_cursor = data_of(&baseline)["cursor"].as_str().expect("cursor");
        assert_ne!(next_cursor, old_cursor, "a changed delta advances the cursor");
        assert_eq!(data_of(&changed)["unchanged"], false);

        // Garbage cursors fail loudly rather than silently resetting.
        let bad = d
            .dispatch(
                &[s("context"), s("status"), s("--delta"), s("--since"), s("garbage")],
                &caller,
            )
            .await;
        assert!(!bad.is_ok());
        assert!(bad.message().contains("--since cursor"), "{}", bad.message());
        assert!(bad.message().contains("unknown or expired"), "{}", bad.message());
    }

    #[tokio::test]
    async fn fill_change_respects_min_change_and_rounds_to_one_decimal() {
        let d = test_dispatcher_persistent().await;
        let caller = test_caller();
        let principal = caller.inv.principal_id;
        // Seed a model whose backend row carries a 200k window before the
        // context character copies it into the context's model slot, so a
        // 24,680-token call is 12.34%.
        {
            let db = d.kernel_db().lock();
            if db.get_character(principal).unwrap().is_none() {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal, format!("model-{}", principal.short()))
                })
                .unwrap();
            }
            db.seed_test_slot_entries(principal, &[("model", "mock", "mock-model")]).unwrap();
            let backend = db.get_backend_by_name("mock").unwrap().unwrap();
            db.set_backend_model(&crate::kernel_db::BackendModelRow {
                backend_id: backend.backend_id,
                model_id: "mock-model".into(),
                context_window: Some(200_000),
                extra: None,
                tunables: Default::default(),
                embedding_profile: None,
            })
            .unwrap();
        }
        let ctx = register_context(&d, Some("fill-child"), None, principal);
        d.kernel_db()
            .lock()
            .assign_stand_in_character(ctx, principal)
            .unwrap();
        {
            let db = d.kernel_db().lock();
            db.set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider: "mock".into(),
                model: "mock-model".into(),
                input_tokens: 24_680,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: 1,
            })
            .unwrap();
        }
        let target = ctx.to_hex();
        let args = |extra: &[&str]| -> Vec<String> {
            let mut v = vec![s("context"), s("status"), target.clone(), s("--delta")];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };

        let baseline = d.dispatch(&args(&[]), &caller).await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().starts_with("[baseline]"), "{}", baseline.message());
        assert!(baseline.message().contains("fill=12.3%"), "{}", baseline.message());
        assert!(!baseline.message().contains("12.34"), "{}", baseline.message());

        // +0.1% jitter: below every threshold except --any.
        d.kernel_db()
            .lock()
            .set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider: "mock".into(),
                model: "mock-model".into(),
                input_tokens: 24_880,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: 2,
            })
            .unwrap();
        for min in ["attention", "op", "fill"] {
            let r = d.dispatch(&args(&["--min-change", min]), &caller).await;
            assert!(r.is_ok(), "{min}: {}", r.message());
            assert!(r.message().starts_with("(unchanged"), "{min}: {}", r.message());
        }
        let any = d.dispatch(&args(&["--min-change", "any"]), &caller).await;
        assert!(any.is_ok(), "{}", any.message());
        assert!(any.message().contains("fill:12.3%->12.4%"), "{}", any.message());

        // A large jump qualifies under the default fill threshold (10%).
        d.kernel_db()
            .lock()
            .set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider: "mock".into(),
                model: "mock-model".into(),
                input_tokens: 140_000,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: 3,
            })
            .unwrap();
        let filled = d.dispatch(&args(&["--min-change", "fill"]), &caller).await;
        assert!(filled.is_ok(), "{}", filled.message());
        assert!(filled.message().contains("fill:12.4%->70.0%"), "{}", filled.message());
        assert!(!filled.message().contains("[baseline]"), "{}", filled.message());

        // Plain status keeps the legacy line format (0-decimal fill) and the
        // `.data` array with the raw percentage.
        let plain = d.dispatch(&[s("context"), s("status"), target.clone()], &caller).await;
        assert!(plain.is_ok(), "{}", plain.message());
        let line = plain.message().lines().next().unwrap_or("");
        assert!(
            line.starts_with(&format!("{}  fill-child  (", ctx.short())),
            "legacy line format changed: {line}"
        );
        assert!(
            line.contains("live/idle  asks=0(0)  fill=70%  stop=-  op=-"),
            "legacy fields changed: {line}"
        );
        let rows = data_of(&plain).as_array().expect("plain status data array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["context_used_pct"].as_f64(), Some(70.0));
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_turn_end() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, worker, caller) = fixture(&d);
        let turn_id = kaijutsu_types::TurnId::new();
        {
            let db = d.kernel_db().lock();
            db.begin_turn(&crate::kernel_db::TurnStart {
                turn_id,
                context_id: worker,
                performer: PrincipalId::new(),
                role: "model".into(),
                provider: "mock".into(),
                model: "mock-model".into(),
                started_at: 1,
            })
            .unwrap();
        }
        let lease = d.kernel().turns().begin(worker);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().contains("running"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        {
            let db = d.kernel_db().lock();
            db.finish_turn(turn_id, 2, "end_turn").unwrap();
        }
        let lease_id = lease.id();
        drop(lease);
        d.kernel().turn_flows().publish(crate::flows::TurnFlow::Completed {
            turn_id: lease_id,
            context_id: worker,
            principal_id: PrincipalId::new(),
            output_block_id: None,
            reason: crate::flows::TurnStopReason::EndTurn,
            origin: Default::default(),
        });

        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on turn end")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("activity:running->idle"), "{}", result.message());
        assert!(result.message().contains("stop:end_turn"), "{}", result.message());
        assert!(matches!(result, KjResult::Ok { data: None, .. }), "{result:?}");
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_ask_change() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, worker, caller) = fixture(&d);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        create_pending_ask(&d, worker, caller.inv.actor_id);

        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on ask change")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("asks:0->1(1)"), "{}", result.message());
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_new_child_creation() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, _worker, caller) = fixture(&d);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(!baseline.message().contains("new-child"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        let created = d
            .dispatch(
                &[s("context"), s("create"), s("kohai-tester"), s("--name"), s("new-child")],
                &caller,
            )
            .await;
        assert!(created.is_ok(), "{}", created.message());

        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on new child creation")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("new-child"), "{}", result.message());
        assert!(result.message().contains("added"), "{}", result.message());
    }

    #[tokio::test]
    async fn delta_wait_times_out_cleanly_without_leaking_subscribers() {
        let d = test_dispatcher_persistent().await;
        let (_lead, _worker, caller) = fixture(&d);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());

        let before_turn = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let before_ledger = d.kernel().ledger_flows().subscriber_count();
        let before_block = d.kernel().block_flows().topic_subscribers("block.status");
        let result = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("0"),
                ],
                &caller,
            )
            .await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().starts_with("(unchanged after "), "{}", result.message());
        assert!(result.message().contains("live:"), "{}", result.message());
        assert!(matches!(result, KjResult::Ok { data: None, .. }), "{result:?}");
        assert_eq!(d.kernel().turn_flows().topic_subscribers("turn.completed"), before_turn);
        assert_eq!(d.kernel().ledger_flows().subscriber_count(), before_ledger);
        assert_eq!(d.kernel().block_flows().topic_subscribers("block.status"), before_block);
    }

    #[tokio::test]
    async fn status_distinguishes_kernel_and_client_placement_and_reports_missing_refs() {
        let d = test_dispatcher_persistent().await;
        let caller = test_caller();
        let lead = register_context(&d, Some("lead"), None, caller.inv.principal_id);
        perform_with_rc_dir(&d, lead, "supervisor");
        let caller = crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(caller.inv.principal_id, Some(lead), caller.inv.session_id),
        );

        let worker = register_context(&d, Some("worker-a"), Some(lead), caller.inv.principal_id);
        perform_with_rc_dir(&d, worker, "actor");
        let ext = register_context(&d, Some("ext-cli"), Some(lead), caller.inv.principal_id);
        {
            let db = d.kernel_db().lock();
            let char_id = PrincipalId::new();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("claude".into()),
                created_at: kaijutsu_types::now_millis() as i64,
                ..character_row(char_id, "ext-agent")
            }).unwrap();
            db.write_context_character_client(ext, char_id, Some(lead)).unwrap();
        }
        // Record a running shell operation on worker-a.
        let cmd_id = BlockId::new(worker, caller.inv.principal_id, 1);
        let out_id = BlockId::new(worker, caller.inv.principal_id, 2);
        let receipt = d
            .kernel()
            .shell_operations()
            .register(worker, caller.inv.principal_id, caller.inv.principal_id, cmd_id, out_id, "echo secret", None)
            .unwrap();

        let res = d.dispatch(&["context", "status", "worker-a", "ext-cli"].map(String::from), &caller).await;
        assert!(res.is_ok(), "{}", res.message());
        // Never leak shell command bodies.
        assert!(!res.message().contains("echo secret"), "{}", res.message());
        let crate::kj::KjResult::Ok { data: Some(data), .. } = &res else {
            panic!("expected Ok with data: {res:?}");
        };
        let rows = data.as_array().expect("json array");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["label"], "worker-a");
        assert_eq!(rows[0]["placement"], "kernel");
        assert_eq!(rows[0]["activity"], "idle");
        assert_eq!(rows[0]["last_operation"]["operation_id"], receipt.operation_id);
        assert_eq!(rows[0]["last_operation"]["status"], "running");
        assert_eq!(rows[1]["label"], "ext-cli");
        assert_eq!(rows[1]["placement"], "client");
        assert_eq!(rows[1]["activity"], "client-driven");

        // --supervisor lists both actors in one call.
        let by_supervisor = d.dispatch(&["context", "status", "--supervisor", "."].map(String::from), &caller).await;
        assert!(by_supervisor.is_ok(), "{}", by_supervisor.message());
        let crate::kj::KjResult::Ok { data: Some(data), .. } = &by_supervisor else {
            panic!("expected Ok with data: {by_supervisor:?}");
        };
        let rows = data.as_array().expect("json array");
        assert_eq!(rows.len(), 2);

        // Missing ref reports individually and exits nonzero while keeping valid rows.
        let mixed = d.dispatch(&["context", "status", "worker-a", "no-such-ctx"].map(String::from), &caller).await;
        assert!(!mixed.is_ok(), "missing ref must fail");
        assert!(mixed.message().contains("worker-a"), "{}", mixed.message());
        assert!(mixed.message().contains("no-such-ctx"), "{}", mixed.message());
    }

    #[tokio::test]
    async fn delta_failed_refs_fail_loudly_and_store_no_baseline() {
        let d = test_dispatcher_persistent().await;
        let (_lead, worker, caller) = fixture(&d);
        for _ in 0..2 {
            let bad = d
                .dispatch(
                    &[s("context"), s("status"), s("no-such-ctx"), s("--delta")],
                    &caller,
                )
                .await;
            assert!(!bad.is_ok(), "missing ref must fail");
            assert!(bad.message().contains("no-such-ctx"), "{}", bad.message());
            assert!(bad.message().contains("ERR"), "{}", bad.message());
        }
        // Combining positional contexts with --supervisor in delta mode is
        // rejected rather than silently co-mingling two scopes.
        let combined = d
            .dispatch(
                &[
                    s("context"), s("status"), worker.to_hex(), s("--supervisor"), s("."),
                    s("--delta"),
                ],
                &caller,
            )
            .await;
        assert!(!combined.is_ok());
        assert!(
            combined.message().contains("does not accept positional contexts"),
            "{}",
            combined.message()
        );
    }

    #[test]
    fn baseline_map_is_bounded_and_pruned_by_scope() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let d = test_dispatcher_persistent().await;
            let binding = |n: usize| ContextStatusBinding {
                caller_context_id: None,
                subject: format!("subject-{n}"),
                scope: format!("scope-{n}"),
                scope_ids: vec![],
            };
            let first_cursor = d.kernel().store_context_status_baseline(
                "k0".into(),
                binding(0),
                "{\"rows\":[]}".into(),
            );
            for i in 1..=600usize {
                d.kernel().store_context_status_baseline(
                    format!("k{i}"),
                    binding(i),
                    "{\"rows\":[]}".into(),
                );
                let (cursors, cursor_order, baselines, baseline_order) =
                    d.kernel().context_status_storage_sizes();
                assert!(cursors <= 512, "cursor map exceeded cap: {cursors}");
                assert!(cursor_order <= 512, "cursor order exceeded cap: {cursor_order}");
                assert!(baselines <= 512, "baseline map exceeded cap: {baselines}");
                assert!(baseline_order <= 512, "baseline order exceeded cap: {baseline_order}");
                assert_eq!(cursor_order, cursors, "cursor order must track its map");
                assert_eq!(baseline_order, baselines, "baseline order must track its map");
            }
            assert!(d.kernel().context_status_baseline("k0").is_none(), "oldest baseline evicted");
            let (_, latest_cursor) = d
                .kernel()
                .context_status_baseline("k600")
                .expect("latest baseline retained");
            assert!(d.kernel().validate_context_status_cursor(&first_cursor, &binding(0)).is_err());
            assert!(d.kernel().validate_context_status_cursor(&latest_cursor, &binding(600)).is_ok());

            let ctx = ContextId::new();
            let scoped = ContextStatusBinding {
                caller_context_id: None,
                subject: "s".into(),
                scope: format!("ctx:{}", ctx.to_hex()),
                scope_ids: vec![ctx],
            };
            let token = d.kernel().store_context_status_baseline(
                "scoped".into(),
                scoped.clone(),
                "{\"rows\":[]}".into(),
            );
            assert!(d.kernel().context_status_baseline("scoped").is_some());
            d.kernel().prune_context_status_for_context(ctx);
            assert!(d.kernel().context_status_baseline("scoped").is_none());
            assert!(d.kernel().validate_context_status_cursor(&token, &scoped).is_err());
        });
    }

    #[test]
    fn cas_advance_rejects_stale_snapshot_and_initial_insert_is_conditional() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let d = test_dispatcher_persistent().await;
            let binding = ContextStatusBinding {
                caller_context_id: None,
                subject: "subject".into(),
                scope: "ctx:1".into(),
                scope_ids: vec![],
            };
            let key = "cas-key".to_string();
            let snap_a = "{\"rows\":[]}".to_string();
            let snap_b =
                "{\"rows\":[{\"key\":\"ctx:1\",\"short_id\":\"1\",\"name\":\"worker\"}]}"
                    .to_string();
            let snap_c =
                "{\"rows\":[{\"key\":\"ctx:2\",\"short_id\":\"2\",\"name\":\"other\"}]}"
                    .to_string();

            // Initial store is insert-if-absent: a concurrent insert wins once.
            let cursor_a = d
                .kernel()
                .insert_context_status_baseline_if_absent(key.clone(), binding.clone(), snap_a.clone())
                .expect("first insert");
            assert!(
                d.kernel()
                    .insert_context_status_baseline_if_absent(
                        key.clone(),
                        binding.clone(),
                        snap_b.clone()
                    )
                    .is_none(),
                "second initial insert must not overwrite the first"
            );
            assert_eq!(d.kernel().context_status_baseline(&key).unwrap().0, snap_a);

            // A newer snapshot advances the baseline.
            let cursor_b = d
                .kernel()
                .advance_context_status_baseline(&key, &cursor_a, binding.clone(), snap_b.clone())
                .expect("current baseline advances");
            assert_eq!(
                d.kernel().context_status_baseline(&key).unwrap(),
                (snap_b.clone(), cursor_b.clone())
            );

            // A stale snapshot carrying the old expected cursor is rejected and
            // cannot roll the baseline back.
            assert!(
                d.kernel()
                    .advance_context_status_baseline(
                        &key,
                        &cursor_a,
                        binding.clone(),
                        snap_c.clone()
                    )
                    .is_none(),
                "stale CAS must be rejected"
            );
            assert_eq!(
                d.kernel().context_status_baseline(&key).unwrap(),
                (snap_b, cursor_b.clone())
            );

            let cursor_c = d
                .kernel()
                .advance_context_status_baseline(&key, &cursor_b, binding, snap_c.clone())
                .expect("fresh expected cursor advances");
            assert_eq!(
                d.kernel().context_status_baseline(&key).unwrap(),
                (snap_c, cursor_c)
            );
        });
    }

    #[tokio::test]
    async fn normalized_scope_and_subject_isolation_reject_foreign_cursors() {
        let d = test_dispatcher_persistent().await;
        let (_lead, worker, caller) = fixture(&d);

        // Positional refs normalize to sorted, deduped canonical IDs: the
        // same target named twice, or in different order, shares one baseline.
        let first = d
            .dispatch(
                &[
                    s("context"), s("status"), worker.to_hex(), s(&worker.short()), s("--delta"),
                ],
                &caller,
            )
            .await;
        assert!(first.is_ok(), "{}", first.message());
        assert!(first.message().starts_with("[baseline]"), "{}", first.message());
        let again = d
            .dispatch(
                &[s("context"), s("status"), s(&worker.short()), s("--delta")],
                &caller,
            )
            .await;
        assert!(again.is_ok(), "{}", again.message());
        assert!(again.message().starts_with("(unchanged"), "{}", again.message());

        // A different effective subject sharing the same context has its own
        // baseline and cannot reuse this caller's cursor.
        let baseline = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"), s("--json"),
                ],
                &caller,
            )
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().starts_with("[baseline]"), "{}", baseline.message());
        let cursor = data_of(&baseline)["cursor"].as_str().expect("cursor").to_string();

        let mut other = caller.clone();
        other.inv.actor_id = PrincipalId::new();
        let other_delta = d
            .dispatch(
                &[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")],
                &other,
            )
            .await;
        assert!(other_delta.is_ok(), "{}", other_delta.message());
        assert!(
            other_delta.message().starts_with("[baseline]"),
            "different subject must not reuse baseline: {}",
            other_delta.message()
        );
        let foreign = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--since"), cursor.clone(),
                ],
                &other,
            )
            .await;
        assert!(!foreign.is_ok());
        assert!(foreign.message().contains("--since cursor"), "{}", foreign.message());
        assert!(foreign.message().contains("different caller"), "{}", foreign.message());

        // A cursor from a supervisor scope is rejected against another scope.
        let wrong_scope = d
            .dispatch(
                &[
                    s("context"), s("status"), worker.to_hex(), s("--delta"), s("--since"), cursor,
                ],
                &caller,
            )
            .await;
        assert!(!wrong_scope.is_ok());
        assert!(wrong_scope.message().contains("different target scope"), "{}", wrong_scope.message());

        // Forged/unknown tokens fail loudly too.
        let forged = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--since"), s("status-00000000000000000000000000000000"),
                ],
                &caller,
            )
            .await;
        assert!(!forged.is_ok());
        assert!(forged.message().contains("unknown or expired"), "{}", forged.message());
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_archive_and_promote_membership_changes() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, worker, caller) = fixture(&d);
        let mut confirmed = caller.clone();
        confirmed.confirmed = true;
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().contains("worker-a"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        let archived = d
            .dispatch(&[s("context"), s("archive"), s(&worker.short())], &confirmed)
            .await;
        assert!(archived.is_ok(), "{}", archived.message());
        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on archive membership change")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("removed"), "{}", result.message());

        // Resurrecting (promote) adds the child back and must wake the next wait.
        let before2 = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d3 = Arc::clone(&d);
        let c3 = caller.clone();
        let waiter2 = tokio::spawn(async move {
            d3.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c3,
            )
            .await
        });
        await_turn_subscriber(&d, before2).await;
        let promoted = d
            .dispatch(&[s("context"), s("promote"), s(&worker.to_hex())], &confirmed)
            .await;
        assert!(promoted.is_ok(), "{}", promoted.message());
        let result2 = tokio::time::timeout(Duration::from_millis(1500), waiter2)
            .await
            .expect("wait must wake on promote resurrection")
            .unwrap();
        assert!(result2.is_ok(), "{}", result2.message());
        assert!(result2.message().contains("worker-a"), "{}", result2.message());
        assert!(result2.message().contains("added"), "{}", result2.message());
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_reparent_out_of_supervisor_scope() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (lead, worker, caller) = fixture(&d);
        let other = register_context(&d, Some("other"), Some(lead), caller.inv.principal_id);
        d.kernel_db()
            .lock()
            .assign_stand_in_character(other, caller.inv.principal_id)
            .unwrap();
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().contains("worker-a"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        let moved = d
            .dispatch(
                &[
                    s("context"), s("set"), s(&worker.short()), s("--supervisor"), s(&other.short()),
                ],
                &caller,
            )
            .await;
        assert!(moved.is_ok(), "{}", moved.message());
        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on reparent out of scope")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("removed"), "{}", result.message());
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_fork_child_creation() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (lead, _worker, caller) = fixture(&d);
        d.block_store()
            .create_document(lead, crate::DocumentKind::Conversation, None)
            .unwrap();
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(!baseline.message().contains("fork-child"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        let forked = d
            .dispatch(&[s("fork"), s("--name"), s("fork-child")], &caller)
            .await;
        assert!(forked.is_ok(), "{}", forked.message());
        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on fork child creation")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("fork-child"), "{}", result.message());
        assert!(result.message().contains("added"), "{}", result.message());
    }

    #[tokio::test]
    async fn delta_wait_wakes_on_demote_to_archive() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, worker, caller) = fixture(&d);
        let mut confirmed = caller.clone();
        confirmed.confirmed = true;
        // First demote leaves the worker live; the second archives it.
        let first = d
            .dispatch(&[s("context"), s("demote"), s(&worker.short())], &confirmed)
            .await;
        assert!(first.is_ok(), "{}", first.message());
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());
        assert!(baseline.message().contains("worker-a"), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        let second = d
            .dispatch(&[s("context"), s("demote"), s(&worker.short())], &confirmed)
            .await;
        assert!(second.is_ok(), "{}", second.message());
        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on demote-to-archive")
            .unwrap();
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("removed"), "{}", result.message());
    }

    #[tokio::test]
    async fn delta_wait_ignores_unrelated_turn_events_and_wakes_on_scoped_one() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, worker, caller) = fixture(&d);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());

        let before = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let rescans_before = d.kernel().context_status_rescan_count();
        let d2 = Arc::clone(&d);
        let c2 = caller.clone();
        let mut waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before).await;
        for _ in 0..1000 {
            if d.kernel().context_status_rescan_count() > rescans_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let initial_rescans = d.kernel().context_status_rescan_count();
        assert!(initial_rescans > rescans_before, "wait must perform its initial read");

        // An event for a context outside the watched scope is filtered out and
        // must not trigger a rescan or wakeup.
        let unrelated = ContextId::new();
        d.kernel().turn_flows().publish(crate::flows::TurnFlow::Requested {
            turn_id: kaijutsu_types::TurnId::new(),
            context_id: unrelated,
            after_block_id: BlockId::new(unrelated, PrincipalId::new(), 1),
            content: String::new(),
            principal_id: PrincipalId::new(),
            continuation_epoch: None,
        });
        // On a paused clock the waiter has handled the event before time moves.
        tokio::time::pause();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            d.kernel().context_status_rescan_count(),
            initial_rescans,
            "unrelated turn event must not trigger a rescan"
        );
        let early = tokio::time::timeout(Duration::from_millis(150), &mut waiter).await;
        assert!(early.is_err(), "unrelated turn event must not wake a scoped wait");
        tokio::time::resume();

        // A scoped event combined with a real transition ("idle" -> "running") wakes it.
        let lease = d.kernel().turns().begin(worker);
        let lease_id = lease.id();
        d.kernel().turn_flows().publish(crate::flows::TurnFlow::Requested {
            turn_id: lease_id,
            context_id: worker,
            after_block_id: BlockId::new(worker, PrincipalId::new(), 1),
            content: String::new(),
            principal_id: PrincipalId::new(),
            continuation_epoch: None,
        });
        let result = tokio::time::timeout(Duration::from_millis(1500), waiter)
            .await
            .expect("wait must wake on scoped turn event")
            .unwrap();
        drop(lease);
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("worker-a"), "{}", result.message());
        assert!(result.message().contains("activity:idle->running"), "{}", result.message());
        assert!(
            d.kernel().context_status_rescan_count() > initial_rescans,
            "scoped turn event must wake and rescan"
        );
    }

    #[tokio::test]
    async fn delta_wait_real_timeout_cancel_and_drop_cleanup() {
        let d = Arc::new(test_dispatcher_persistent().await);
        let (_lead, _worker, caller) = fixture(&d);
        let baseline = d
            .dispatch(&[s("context"), s("status"), s("--supervisor"), s("."), s("--delta")], &caller)
            .await;
        assert!(baseline.is_ok(), "{}", baseline.message());

        // Non-zero timeout really waits and reports elapsed seconds.
        let started = Instant::now();
        let timed = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("1"),
                ],
                &caller,
            )
            .await;
        assert!(timed.is_ok(), "{}", timed.message());
        assert!(timed.message().starts_with("(unchanged after "), "{}", timed.message());
        assert!(timed.message().contains("live:"), "{}", timed.message());
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(started.elapsed() < Duration::from_secs(4));

        let before_turn = d.kernel().turn_flows().topic_subscribers("turn.completed");
        let before_ledger = d.kernel().ledger_flows().subscriber_count();
        let before_block = d.kernel().block_flows().topic_subscribers("block.status");

        // Cancel stops a parked wait promptly and drops its subscriptions.
        let mut cancel_caller = caller.clone();
        cancel_caller.cancel = tokio_util::sync::CancellationToken::new();
        let d2 = Arc::clone(&d);
        let c2 = cancel_caller.clone();
        let waiter = tokio::spawn(async move {
            d2.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c2,
            )
            .await
        });
        await_turn_subscriber(&d, before_turn).await;
        cancel_caller.cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_millis(1000), waiter)
            .await
            .expect("cancel must stop a parked wait")
            .unwrap();
        assert!(!cancelled.is_ok());
        assert!(cancelled.message().contains("cancelled"), "{}", cancelled.message());
        assert_eq!(d.kernel().turn_flows().topic_subscribers("turn.completed"), before_turn);
        assert_eq!(d.kernel().ledger_flows().subscriber_count(), before_ledger);
        assert_eq!(d.kernel().block_flows().topic_subscribers("block.status"), before_block);

        // Dropping the waiter future also releases its subscriptions.
        let mut drop_caller = caller.clone();
        drop_caller.cancel = tokio_util::sync::CancellationToken::new();
        let d3 = Arc::clone(&d);
        let c3 = drop_caller.clone();
        let waiter = tokio::spawn(async move {
            d3.dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--delta"),
                    s("--wait"), s("--timeout"), s("5"),
                ],
                &c3,
            )
            .await
        });
        await_turn_subscriber(&d, before_turn).await;
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(d.kernel().turn_flows().topic_subscribers("turn.completed"), before_turn);
        assert_eq!(d.kernel().ledger_flows().subscriber_count(), before_ledger);
        assert_eq!(d.kernel().block_flows().topic_subscribers("block.status"), before_block);
    }

    #[tokio::test]
    async fn timeout_overflow_is_a_clean_command_error() {
        let d = test_dispatcher_persistent().await;
        let (_lead, _worker, caller) = fixture(&d);
        let huge = d
            .dispatch(
                &[
                    s("context"), s("status"), s("--supervisor"), s("."), s("--wait"),
                    s("--timeout"), s("18446744073709551615"),
                ],
                &caller,
            )
            .await;
        assert!(!huge.is_ok());
        assert!(huge.message().contains("--timeout"), "{}", huge.message());
        assert!(huge.message().contains("too large"), "{}", huge.message());
    }
}
