//! Wait for a context to become idle or for selected work to finish.
//!
//! Context waits require both evidence that a turn ran and no accepted turns
//! left in flight. Terminal events wake the reader and supply outcome details;
//! the turn registry owns liveness. Subscribe before reading the block log so
//! a completion between those operations cannot be missed. Quiet polling reads
//! the log and liveness again when events are lost. A pending ask in the
//! context whose reviewer is the waiter ends a context wait first: the
//! context is blocked on the waiter.
//!
//! The tail is a window over the durable log. `--since` advances a caller-owned
//! cursor; readers do not consume one another's results.

use std::time::Duration;

use clap::{Parser, ValueEnum};
use kaijutsu_types::{BlockKind, BlockSnapshot, ContentType, Role, Status};
use tokio::time::Instant;

use crate::flows::{BlockFlow, FlowRecv};

use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};

#[path = "wait_selection.rs"]
mod selection;

/// Maximum interval between state reads while no turn event arrives.
const QUIET: std::time::Duration = std::time::Duration::from_secs(3);

/// How much of an enclosing shell call's `timeout_ms` budget `kj wait` leaves
/// for the shell to turn its status into a result before the shell's own
/// timer cancels the command.
const SHELL_DEADLINE_MARGIN: Duration = Duration::from_millis(100);

/// Parse `--timeout <duration>` into whole seconds: a bare integer (`120`, or
/// `0` for an instant poll) or an explicit `s` suffix (`90s`, `0s`), or
/// `kj ledger list --since`'s own integer+unit grammar (`20m`, `2h`, `7d`)
/// reused rather than duplicated — see [`super::ledger::parse_since_duration_ms`].
fn parse_timeout_seconds(s: &str) -> Result<u64, String> {
    let bad = || {
        format!(
            "kj wait: invalid --timeout {s:?} — use an integer number of seconds, an integer \
             followed by s, or by m/h/d, e.g. 0, 90, 90s, 20m, 2h, 7d"
        )
    };
    if s.is_empty() {
        return Err(bad());
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse::<u64>().map_err(|_| bad());
    }
    if let Some(digits) = s.strip_suffix('s') {
        return digits.parse::<u64>().map_err(|_| bad());
    }
    let ms = super::ledger::parse_since_duration_ms(s).map_err(|_| bad())?;
    Ok((ms / 1000) as u64)
}

/// The longest `kj wait` may park for a requested timeout of `seconds`,
/// clamped below the enclosing shell call's kill deadline when there is one.
/// Without a shell deadline (a person's own shell, rc, tests) the request is
/// honored exactly.
fn wait_budget(seconds: u64, caller: &KjCaller) -> Duration {
    let requested = Duration::from_secs(seconds);
    let Some(deadline) = caller.inv.shell_deadline else {
        return requested;
    };
    let available = deadline.saturating_duration_since(Instant::now());
    requested.min(available.saturating_sub(SHELL_DEADLINE_MARGIN))
}

/// What a tail entry may carry.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum TailFilter {
    /// Prose and failures — what the turn said and what broke.
    Text,
    /// Adds tool calls and their results.
    Tools,
    /// Every block, thinking and trace included.
    All,
}

impl TailFilter {
    /// Whether a block of this kind belongs in the tail.
    fn admits(self, kind: BlockKind) -> bool {
        match self {
            Self::All => true,
            // Shared with the MCP progress relay's `progress_line`, so a
            // streamed turn and its tail admit the same kinds.
            Self::Tools => kind.narrates_turn(),
            Self::Text => matches!(kind, BlockKind::Text | BlockKind::Error),
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "wait",
    about = "Wait for selected work, a turn, shell operation, ask, kaish job, incoming drift, board post, or timer.",
    after_help = "In a model's standalone foreground shell, a new prompt can end a context, --operation, --ask or --job wait early. A report with resolved_by: input means the wait ended, not the work. Check the same target again for the result.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct WaitArgs {
    /// Wait once for 1–3600 seconds. Cancelling the command stops the timer.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=3600),
        conflicts_with_all = ["operation", "ask", "job", "from", "topic", "after", "since", "timeout", "max_blocks", "max_bytes", "include", "target"])]
    timer: Option<u64>,
    /// With --from or --topic, recheck after 1, 1, 4, 4 and 40 minutes, then stop.
    /// The default timeout is 120s. Use --timeout 1h for the full 50-minute schedule.
    #[arg(long, conflicts_with = "timer")]
    adaptive: bool,
    /// Wait for this shell operation to finish, including any approval wait.
    #[arg(long, conflicts_with_all = ["ask", "job", "since"])]
    operation: Option<String>,
    /// With --operation, report status and exit code without command text, output or notices. Omit to read the full receipt.
    #[arg(long, requires = "operation", conflicts_with_all = ["ask", "job", "from", "topic", "on", "timer", "since", "adaptive", "include", "max_blocks", "max_bytes"])]
    brief: bool,
    /// Wait for this ask's decision.
    #[arg(long, conflicts_with_all = ["operation", "job", "since"])]
    ask: Option<String>,
    /// Wait for this process-local kaish job in the target context.
    #[arg(long, conflicts_with_all = ["operation", "ask", "since"])]
    job: Option<u64>,
    /// Wait for a visible drift from this character in your current context.
    #[arg(long, conflicts_with_all = ["operation", "ask", "job", "topic", "target", "max_blocks", "max_bytes", "include"])]
    from: Option<String>,
    /// Wait for posts in this board topic.
    #[arg(long, conflicts_with_all = ["operation", "ask", "job", "since", "target", "max_blocks", "max_bytes", "include"])]
    topic: Option<String>,
    /// With `--topic`, report posts after this post number (defaults to 0).
    #[arg(long, requires = "topic", conflicts_with_all = ["from", "operation", "ask", "job", "since", "target", "max_blocks", "max_bytes", "include"])]
    after: Option<usize>,
    /// Wait for '@actors' (direct workers' pending asks, holds, or abnormal stops), '@replies' (new tracked results), or '@actors,@replies'. '@actors:attention' is an alias for '@actors'. Returns IDs, not content.
    #[arg(long, value_name = "SELECTORS", conflicts_with_all = ["operation", "ask", "job", "from", "topic", "after", "timer", "adaptive", "target", "max_blocks", "max_bytes", "include"])]
    on: Option<String>,
    /// Resume `--on` or `--from` from its returned cursor, or report only blocks after this block ID.
    #[arg(long)]
    since: Option<String>,
    /// Stop after this long (`120`, `90s`, `20m`, `2h`, `7d`). `0` takes a snapshot without waiting.
    #[arg(long, default_value_t = 120, value_parser = parse_timeout_seconds)]
    timeout: u64,
    /// Keep at most this many blocks in the tail, newest kept.
    #[arg(long, default_value_t = 20)]
    max_blocks: usize,
    /// Truncate each block's text at this many bytes.
    #[arg(long, default_value_t = 2048)]
    max_bytes: usize,
    /// What the tail carries.
    #[arg(long, value_enum, default_value_t = TailFilter::Text)]
    include: TailFilter,
    /// Target context (label or id); defaults to the current context.
    target: Option<String>,
}

/// Whether a block is an *input* to a turn rather than something a turn
/// produced. A turn is seeded by a user block or a system instruction
/// (`Role::System` / `BlockKind::Text`) and answers with model and tool
/// blocks. System diagnostic/epilogue blocks — a settlement `Trace`, a stream
/// `Error`, or a turn-end `Notification` — are written *after* the answer and
/// must not move the anchor past it, or an idle context whose log ends in one
/// never satisfies the ran-guard. A ping notice is the one notification that
/// seeds a turn, and its admission mints the turn lease before it can be
/// waited on, so the turn registry covers that window.
fn is_turn_input(b: &BlockSnapshot) -> bool {
    match b.role {
        Role::User => true,
        Role::System => b.kind == BlockKind::Text,
        _ => false,
    }
}

/// Index of the block the current turn hangs off — the last turn input in the
/// log. `None` when the log holds no input at all, which reads as "anchor
/// before everything".
fn derive_anchor(blocks: &[BlockSnapshot]) -> Option<usize> {
    blocks.iter().rposition(is_turn_input)
}

/// The durable verdict: the turn both **ran** (a block sits after `floor`)
/// and **settled** (no turn in flight, per `Kernel::turn_in_flight` — not
/// block status; see that method's doc for why).
///
/// The ran-guard is what makes unconditional quiet-polling safe. Between the
/// seed landing and the turn's first block the context is idle but the turn
/// has not happened yet; resolving there would report a finished turn before
/// the model ever spoke. A failed turn can end without any model block — its
/// stream `Error` and turn-end notice are the only evidence it ran — so the
/// guard admits any block written after the anchor, not only a model one.
fn turn_ran_and_settled(blocks: &[BlockSnapshot], floor: Option<usize>, in_flight: bool) -> bool {
    if in_flight {
        return false;
    }
    let start = floor.map_or(0, |i| i + 1);
    blocks.get(start..).is_some_and(|rest| !rest.is_empty())
}

/// Truncate at a UTF-8 character boundary at or below `max` bytes.
///
/// Returns the kept prefix and whether anything was dropped. Byte-slicing a
/// `String` at an arbitrary index panics mid-codepoint; flooring to a boundary
/// is what makes a byte budget safe on prose that is not ASCII.
fn truncate_at_bytes(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let end = s
        .char_indices()
        .map(|(i, _)| i)
        .take_while(|&i| i <= max)
        .last()
        .unwrap_or(0);
    (&s[..end], true)
}

/// A finished operation's outcome for the text of `kj wait --operation`:
/// ` (<status>, exit <code>)` and then each nonempty stream, keeping its last
/// `max_bytes`, where a run's verdict and final error are. A brief wait
/// omits both streams from text and structured data.
fn operation_outcome(envelope: &kaijutsu_types::shell_envelope::ShellEnvelope, max_bytes: Option<usize>) -> String {
    let status = envelope.status.as_str();
    let exit = envelope.exit_code.map_or_else(|| "no exit code".to_string(), |c| format!("exit {c}"));
    let mut out = format!(" ({status}, {exit})");
    let Some(max_bytes) = max_bytes else {
        if envelope.warning.is_some() || envelope.error.is_some() {
            out.push_str("; read the full receipt for diagnostics");
        }
        return out;
    };
    for (name, text) in [("stdout", &envelope.stdout), ("stderr", &envelope.stderr)] {
        if text.is_empty() {
            continue;
        }
        let (kept, truncated) = last_bytes(text, max_bytes);
        out.push_str(&format!("\n{name}:"));
        if truncated {
            out.push_str(&format!("\n[the last {} of {} bytes; the full text is in data.state.envelope]", kept.len(), text.len()));
        }
        out.push_str(&format!("\n{}", kept.trim_end_matches('\n')));
    }
    out
}

/// The suffix of `s` at most `max` bytes long, starting on a UTF-8
/// character boundary, and whether anything was dropped.
fn last_bytes(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let start = (s.len() - max..=s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(s.len());
    (&s[start..], true)
}

/// One rendered tail entry.
fn tail_entry(b: &BlockSnapshot, max_bytes: usize) -> serde_json::Value {
    let body = if b.content.is_empty() {
        b.stderr.as_deref().unwrap_or("")
    } else {
        b.content.as_str()
    };
    let (text, truncated) = truncate_at_bytes(body, max_bytes);
    let mut entry = serde_json::json!({
        "id": b.id.to_key(),
        "role": format!("{:?}", b.role).to_lowercase(),
        "kind": format!("{:?}", b.kind).to_lowercase(),
        "status": format!("{:?}", b.status).to_lowercase(),
        "content": text,
        "truncated": truncated,
    });
    if let Some(name) = &b.tool_name {
        entry["tool_name"] = serde_json::Value::String(name.clone());
    }
    entry
}

/// The tail: blocks after `since`, filtered, capped to the newest `max_blocks`.
///
/// Returns the entries and how many admitted blocks were dropped off the front
/// to honor the cap, so a caller can tell a short turn from a trimmed one.
/// The verdict of the last successful `done` call after `since`: its status
/// and feedback, as the tool's result states them (`status: feedback`).
fn done_verdict(blocks: &[BlockSnapshot], since: Option<usize>) -> Option<(String, String)> {
    let start = since.map_or(0, |i| i + 1);
    let after = blocks.get(start..).unwrap_or_default();
    after.iter().rev().find_map(|result| {
        if result.kind != BlockKind::ToolResult || result.is_error {
            return None;
        }
        let call = after.iter().find(|b| Some(b.id) == result.tool_call_id)?;
        if call.tool_name.as_deref() != Some(crate::runtime::llm_stream::DONE_TOOL) {
            return None;
        }
        let (status, feedback) = result.content.split_once(": ")?;
        Some((status.to_string(), feedback.to_string()))
    })
}

fn build_tail(
    blocks: &[BlockSnapshot],
    since: Option<usize>,
    filter: TailFilter,
    max_blocks: usize,
    max_bytes: usize,
) -> (Vec<serde_json::Value>, usize) {
    let start = since.map_or(0, |i| i + 1);
    let admitted: Vec<&BlockSnapshot> = blocks
        .get(start..)
        .unwrap_or_default()
        .iter()
        .filter(|b| filter.admits(b.kind))
        .collect();
    let omitted = admitted.len().saturating_sub(max_blocks);
    let kept = admitted
        .iter()
        .skip(omitted)
        .map(|b| tail_entry(b, max_bytes))
        .collect();
    (kept, omitted)
}

// Subscribe on each pass through the park loop. A notification only asks us
// to recheck the target and the caller's current ingress, in that order.
struct PromptWake(Option<tokio::sync::watch::Receiver<bool>>);

impl PromptWake {
    fn subscribe(dispatcher: &KjDispatcher, caller: &KjCaller) -> Self {
        Self(caller.inv.foreground_shell_turn().and_then(|(context, turn)| {
            dispatcher.kernel().turns().watch_pending_submit(context, turn)
        }))
    }

    fn pending(&self) -> bool {
        self.0.as_ref().is_some_and(|rx| *rx.borrow())
    }

    async fn changed(self) {
        let Some(mut rx) = self.0 else { return std::future::pending().await };
        let _ = rx.changed().await;
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_wait(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        // A bare `kj wait` is valid — it waits on the current context — so an
        // empty argv is the all-default parse, never a help request.
        let parsed = match super::parse_args::<WaitArgs>("wait", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        if let Some(selectors) = parsed.on.as_deref() {
            return self.wait_for_selection(selectors, &parsed, caller).await;
        }

        if let Some(seconds) = parsed.timer {
            let budget = wait_budget(seconds, caller);
            let clamped = budget < Duration::from_secs(seconds);
            return tokio::select! {
                biased;
                _ = caller.cancel.cancelled() => KjResult::Err("kj wait: cancelled".into()),
                _ = tokio::time::sleep(budget) => if clamped {
                    KjResult::ok_ephemeral_with_data(
                        "Timeout reached.".to_string(), ContentType::Plain,
                        serde_json::json!({"kind":"timer", "status":"timeout", "seconds":seconds,
                            "elapsed_ms": budget.as_millis() as u64}),
                    )
                } else {
                    KjResult::ok_ephemeral_with_data(
                        format!("Timer elapsed after {seconds}s"), ContentType::Plain,
                        serde_json::json!({"kind":"timer", "status":"elapsed", "seconds":seconds}),
                    )
                },
            };
        }

        if parsed.from.is_some() || parsed.topic.is_some() {
            let Some(deadline) = Instant::now().checked_add(wait_budget(parsed.timeout, caller)) else {
                return KjResult::Err("kj wait: --timeout is too large".into());
            };
            let schedule = super::wait_schedule::Schedule::new(Instant::now(), deadline, parsed.adaptive);
            if let Some(sender) = parsed.from.as_deref() {
                return self.wait_for_drift(sender, parsed.since.as_deref(), schedule, caller).await;
            }
            if let Some(topic) = parsed.topic.as_deref() {
                return self.wait_for_topic_scheduled(topic, parsed.after, schedule, caller).await;
            }
        } else if parsed.adaptive {
            return KjResult::Err("kj wait: --adaptive requires --from or --topic".into());
        }

        let target = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg(parsed.target.as_deref(), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj wait: {e}")),
            }
        };

        if let Some(operation) = parsed.operation.as_deref() {
            let home = self.kernel_db().lock().actor_check_home(&caller.inv, operation);
            match home {
                Ok(Some(home)) if Some(target) == caller.inv.context_id => return self.wait_for_work(home, &parsed, caller).await,
                Ok(Some(_)) => return KjResult::Err("kj wait: read actor checks from the current context, without a target".into()),
                Err(e) => return KjResult::Err(format!("kj wait: {e}")),
                Ok(None) => {}
            }
        }
        if parsed.operation.is_some() || parsed.ask.is_some() || parsed.job.is_some() {
            return self.wait_for_work(target, &parsed, caller).await;
        }

        // Subscribe BEFORE the first read of the log. A turn can finish between
        // the read and the subscribe, and the bus has no catch-up — a
        // subscription taken second would park until the timeout on a turn that
        // was already over.
        let mut sub = self.kernel().turn_flows().subscribe("turn.*");
        // An ask the waiter reviews ends the wait: the lane is blocked on the
        // waiter itself. Subscribed before the first read for the same reason.
        let mut ledger = self.kernel().ledger_flows().subscribe("ledger.changed");
        let mut ledger_open = true;

        let since_key = parsed.since.clone();
        let started = std::time::Instant::now();
        let deadline = started + wait_budget(parsed.timeout, caller);
        let mut terminal: Option<(&str, String, Option<String>)> = None;
        let mut bus_open = true;

        loop {
            // Held console drifts are redacted for every kj caller, the owner
            // included; drafts stay so turn detection reads the live log.
            let blocks = match self.blocks.block_snapshots_without_held(target) {
                Ok(b) => b,
                Err(e) => return KjResult::Err(format!("kj wait: {e}")),
            };

            // `--since` floors both the tail and the ran-guard. Flooring the
            // ran-guard is what makes `kj drive` without a seed waitable: with
            // no fresh input block the anchor stays on the previous turn's
            // seed, and the model blocks already after it would otherwise read
            // as "this turn ran".
            let since_idx = match &since_key {
                Some(key) => match self.resolve_block_id(key, parsed.target.as_deref(), caller) {
                    Ok(id) => match blocks.iter().position(|b| b.id == id) {
                        Some(i) => Some(i),
                        None => {
                            return KjResult::Err(format!(
                                "kj wait: --since block '{key}' is not in this context's log"
                            ));
                        }
                    },
                    Err(e) => return KjResult::Err(format!("kj wait: {e}")),
                },
                None => None,
            };
            let floor = match (derive_anchor(&blocks), since_idx) {
                (Some(a), Some(s)) => Some(a.max(s)),
                (a, s) => a.or(s),
            };

            // Liveness comes from the kernel's turn registry, not block
            // status: a block left `Running` by a killed or timed-out tool
            // call would otherwise poison every future wait on this context
            // (block status never returns to idle on its own), and the gap
            // between a tool result landing and the next model block is a
            // live LLM round trip during which nothing is `Running` even
            // though the turn is very much still going.
            let ask = match self.pending_ask_for(target, caller.inv.actor_id) {
                Ok(ask) => ask,
                Err(e) => return KjResult::Err(format!("kj wait: {e}")),
            };
            let prompt = PromptWake::subscribe(self, caller);
            let input = prompt.pending();
            // An accepted prompt is already in our log. Even if a poll or an
            // ask wins, don't echo it as tool output before mailbox delivery.
            // Ending the report at the incoming cursor also keeps it unread.
            let at_cursor = &blocks[..since_idx.map_or(0, |i| i + 1)];
            let visible = if input && caller.inv.context_id == Some(target) { at_cursor } else { &blocks[..] };
            if let Some(ask) = ask {
                return self.ask_report(target, visible, since_idx, &parsed, ask, started);
            }

            // A deferred rotation still settling holds the label after its turn
            // is gone: the wait is not over until the label has moved.
            let in_flight = self.kernel().turn_in_flight(target) || self.kernel().turns().rotation_settling(target);
            if !in_flight && let Some((status, detail, output)) = &terminal {
                return self.wait_report(target, visible, since_idx, &parsed, status,
                    Some(detail.clone()), output.clone(), "event", started);
            }
            if turn_ran_and_settled(&blocks, floor, in_flight) {
                return self.wait_report(
                    target, visible, since_idx, &parsed, "completed", None, None, "log", started,
                );
            }

            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return self.wait_report(
                    target, visible, since_idx, &parsed, "running", None, None, "timeout", started,
                );
            }

            if caller.cancel.is_cancelled() {
                return KjResult::Err("kj wait: cancelled".into());
            }
            if input {
                return self.wait_report(target, at_cursor, since_idx, &parsed, "running",
                    Some("new prompt in this turn".into()), None, "input", started);
            }

            // A closed subscription must not spin or disable the other wakes.
            let msg = tokio::select! {
                _ = caller.cancel.cancelled() => return KjResult::Err("kj wait: cancelled".into()),
                _ = prompt.changed() => continue,
                _ = tokio::time::sleep(remaining.min(QUIET)) => continue,
                msg = sub.recv(), if bus_open => match msg {
                    Some(msg) => msg,
                    None => { bus_open = false; continue; }
                },
                event = ledger.recv_event(), if ledger_open => {
                    if event.is_none() { ledger_open = false; }
                    continue;
                }
            };
            terminal = match msg.payload {
                crate::flows::TurnFlow::Completed { context_id, output_block_id, reason, .. }
                    if context_id == target => Some(("completed", format!("{reason:?}"), output_block_id.map(|b| b.to_key()))),
                crate::flows::TurnFlow::Failed { context_id, error, .. }
                    if context_id == target => Some(("failed", error, None)),
                _ => continue,
            };
        }
    }

    /// A fresh waiter takes the current version as its floor. A delivery after
    /// that read but before subscribe is still in the first durable scan.
    async fn wait_for_drift(&self, sender_name: &str, since: Option<&str>, mut schedule: super::wait_schedule::Schedule, caller: &KjCaller) -> KjResult {
        let context = match caller.require_context() {
            Ok(id) => id,
            Err(result) => return result,
        };
        let not_owned = || KjResult::Err("kj wait: --from requires a context you perform or own".into());
        match self.holds_context_authority(caller, context) {
            Ok(true) => {}
            Ok(false) => return not_owned(),
            Err(e) => return KjResult::Err(format!("kj wait: authorization unavailable: {e}")),
        }
        let character = self.kernel_db().lock().get_character_by_name(sender_name);
        let sender = match character {
            Ok(Some(character)) => character.principal_id,
            Ok(None) => return KjResult::Err(format!("kj wait: no character named {sender_name:?}")),
            Err(error) => return KjResult::Err(format!("kj wait: {error}")),
        };
        let head = match self.kernel_db().lock().drift_delivery_head(context, sender) {
            Ok(head) => head,
            Err(error) => return KjResult::Err(format!("kj wait: {error}")),
        };
        let prefix = format!("drift-v1:{}:{}:", context.to_hex(), sender.to_hex());
        let cursor = |version| format!("{prefix}{version}");
        let mut after = match since {
            None => head,
            Some(since) => match since.strip_prefix(&prefix).and_then(|s| s.parse::<u64>().ok()) {
                Some(version) if version <= head => version,
                _ => return KjResult::Err("kj wait: --since must be a drift cursor for this context and sender".into()),
            },
        };
        let subscribe = || self.kernel().block_flows().subscribe_filtered("block.*", move |event| {
            event.context_id() == context && match event {
                BlockFlow::Inserted { block, .. } => block.id.principal_id == sender && block.kind == BlockKind::Drift,
                BlockFlow::StatusChanged { block_id, status: Status::Done, .. } => block_id.principal_id == sender,
                _ => false,
            }
        });
        let mut sub = subscribe();
        let timeout = |after| {
            let cursor = cursor(after);
            KjResult::ok_ephemeral_with_data(
                format!("No drift from {sender_name}; cursor: {cursor}\nTimeout reached."),
                ContentType::Plain,
                serde_json::json!({"kind":"drift", "status":"timeout", "sender":sender_name, "cursor":cursor}),
            )
        };
        let cancelled = || KjResult::Err("kj wait: cancelled".into());
        loop {
            if caller.cancel.is_cancelled() {
                return cancelled();
            }
            let candidates = self.kernel_db().lock().drift_deliveries_after(context, sender, after);
            let candidates = match candidates {
                Ok(rows) => rows,
                Err(error) => return KjResult::Err(format!("kj wait: {error}")),
            };
            let more = !candidates.is_empty();
            if more && !self.blocks.contains(context)
                && let Err(error) = self.blocks.load_one_from_db(context) {
                return KjResult::Err(format!("kj wait: {error}"));
            }
            for (version, id) in candidates {
                if caller.cancel.is_cancelled() {
                    return cancelled();
                }
                let block = match self.blocks.get_block_snapshot(context, &id) {
                    Ok(block) => block,
                    Err(error) => return KjResult::Err(format!("kj wait: {error}")),
                };
                after = version;
                let Some(block) = block.filter(|b| b.kind == BlockKind::Drift && b.status == Status::Done
                    && !b.excluded && !b.ephemeral) else { continue; };
                // Ownership can change while the waiter is parked.
                match self.holds_context_authority(caller, context) {
                    Ok(true) => {}
                    Ok(false) => return not_owned(),
                    Err(e) => return KjResult::Err(format!("kj wait: authorization unavailable: {e}")),
                }
                let cursor = cursor(after);
                return KjResult::ok_ephemeral_with_data(
                    format!("Drift from {sender_name} — cursor: {cursor}\n\n{}", block.content), ContentType::Plain,
                    serde_json::json!({"kind":"drift", "status":"delivered", "sender":sender_name,
                        "cursor":cursor, "block_id":id.to_key(), "body":block.content}),
                );
            }
            let Some(deadline) = schedule.next(Instant::now()) else {
                return timeout(after);
            };
            if more {
                // Catch-up scans bounded pages, and yields between them so the
                // cancellation owner can run even after a large hidden prefix.
                tokio::task::yield_now().await;
                continue;
            }
            tokio::select! {
                biased;
                _ = caller.cancel.cancelled() => return cancelled(),
                // A delivery may already be durable when both branches become ready.
                _ = tokio::time::sleep_until(deadline) => continue,
                event = sub.recv_event() => match event {
                    Some(FlowRecv::Message(_)) => {},
                    Some(FlowRecv::Terminated(_)) => sub = subscribe(),
                    None => return KjResult::Err("kj wait: block flow closed".into()),
                },
            }
        }
    }

    /// Render the outcome: a compact human line plus the structured payload a
    /// delegating player reads.
    async fn wait_for_work(&self, context_id: kaijutsu_types::ContextId, args: &WaitArgs, caller: &KjCaller) -> KjResult {
        let started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + wait_budget(args.timeout, caller);
        let mut ledger = self.kernel().ledger_flows().subscribe("ledger.changed");
        loop {
            let mut outcome = None;
            let (kind, id, settled, state) = if let Some(id) = &args.ask {
                let row = match self.kernel_db().lock().get_approval(id) {
                    Ok(Some(row)) if row.context_id == context_id.as_bytes() => row,
                    Ok(_) => return KjResult::Err(format!("kj wait: ask {id} not found in context {context_id}")),
                    Err(e) => return KjResult::Err(format!("kj wait: {e}")),
                };
                let description = match self.concealed_ask_description(&row) {
                    Ok(description) => description,
                    Err(e) => return KjResult::Err(format!("kj wait: {e}")),
                };
                let mut state = serde_json::json!(row);
                state["description"] = serde_json::json!(description);
                ("ask", id.clone(), row.status.is_terminal(), state)
            } else if let Some(id) = &args.operation {
                let state = match self.kernel().shell_operations().get(id, context_id) {
                    Ok(Some(state)) => state,
                    Ok(None) => return KjResult::Err(format!("kj wait: operation {id} not found in context {context_id}")),
                    Err(e) => return KjResult::Err(format!("kj wait: {e}")),
                };
                let retention_error = self.kernel().shell_operations().retention_error(
                    &crate::shell_operations::RetentionKey::Operation(id.clone()));
                let value = if args.brief {
                    // Project before serialization. A command can itself have returned
                    // a full receipt, including its own structured output.
                    serde_json::json!({
                        "receipt": {"ask_id": state.receipt.ask_id},
                        "has_retention_error": retention_error.is_some(),
                        "envelope": state.envelope.as_ref().map(|e| serde_json::json!({
                            "status": e.status, "exit_code": e.exit_code, "did_spill": e.did_spill,
                            "has_warning": e.warning.is_some(), "has_error": e.error.is_some(),
                        })),
                    })
                } else {
                    let mut value = serde_json::json!(state);
                    let notifications = match crate::runtime::completion_notice::operation_summaries(&self.kernel_db().lock(), id) {
                        Ok(notices) => notices,
                        Err(error) => return KjResult::Err(format!("kj wait: could not read completion notifications: {error}")),
                    };
                    value["notifications"] = serde_json::json!(notifications);
                    value["retention_error"] = serde_json::json!(retention_error);
                    value
                };
                outcome = state.envelope.as_ref().map(|e| operation_outcome(e, (!args.brief).then_some(args.max_bytes)));
                ("operation", id.clone(), state.completed_at.is_some(), value)
            } else {
                let id = kaish_kernel::scheduler::JobId(args.job.expect("one work selector"));
                let manager = self.kernel().context_job_manager(context_id);
                let Some(job) = manager.get(id).await else {
                    return KjResult::Err(format!("kj wait: job {id} not found in context {context_id}"));
                };
                let settled = matches!(job.status,
                    kaish_kernel::scheduler::JobStatus::Done
                    | kaish_kernel::scheduler::JobStatus::Failed
                    | kaish_kernel::scheduler::JobStatus::Killed);
                ("job", id.to_string(), settled, serde_json::json!(job))
            };
            let timed_out = !settled && tokio::time::Instant::now() >= deadline;
            let prompt = if settled || timed_out {
                PromptWake(None)
            } else if caller.cancel.is_cancelled() {
                return KjResult::Err("kj wait: cancelled".into());
            } else {
                PromptWake::subscribe(self, caller)
            };
            let input = prompt.pending();
            if settled || timed_out || input {
                let status = if settled { "done" } else { "running" };
                let mut message = format!("{kind} {id}: {status}");
                if settled && let Some(outcome) = outcome {
                    message.push_str(&outcome);
                }
                if args.ask.is_some() && let Some(decision) = state["status"].as_str() {
                    message.push_str(&format!(" ({decision})"));
                }
                if args.brief && let Some(ask) = state["receipt"]["ask_id"].as_str() {
                    message.push_str(&format!("; last ask: {ask}"));
                }
                if args.brief && state["has_retention_error"] == true {
                    message.push_str("\nCould not retain the outcome. Read the full receipt before retrying.");
                }
                if timed_out {
                    message.push_str("\nTimeout reached.");
                }
                let mut data = serde_json::json!({
                    "kind": kind, "id": id, "context_id": context_id,
                    "status": status, "timed_out": timed_out, "state": state,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                });
                if input {
                    message.push_str("\nWait ended for a new prompt in this turn.");
                    data["resolved_by"] = serde_json::json!("input");
                }
                return KjResult::ok_with_data(message, data);
            }
            // State is authoritative. Quiet polling recovers missed events and
            // observes job completion without consuming its result or handle.
            tokio::select! {
                _ = caller.cancel.cancelled() => return KjResult::Err("kj wait: cancelled".into()),
                _ = prompt.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {}
                _ = tokio::time::sleep(QUIET) => {}
                event = ledger.recv_event(), if args.ask.is_some() => {
                    if event.is_none() {
                        return KjResult::Err("kj wait: ledger notification stream closed".into());
                    }
                }
            }
        }
    }

    /// The oldest pending ask in `context` whose stored reviewer is `reviewer`.
    fn pending_ask_for(
        &self, context: kaijutsu_types::ContextId, reviewer: kaijutsu_types::PrincipalId,
    ) -> Result<Option<approval_ledger::types::ApprovalRow>, String> {
        let asks = self.kernel_db().lock().list_pending_asks().map_err(|e| e.to_string())?;
        Ok(asks.into_iter()
            .filter(|row| row.context_id == context.as_bytes()
                && row.reviewer_id.as_deref() == Some(reviewer.as_bytes().as_slice()))
            .min_by_key(|row| row.created_at))
    }

    /// The ask's description as kj may show it: a drift ask states the held
    /// drift's text, which no kj caller reads. An ask that cannot be summarized
    /// is an error rather than shown whole.
    fn concealed_ask_description(&self, row: &approval_ledger::types::ApprovalRow) -> Result<String, String> {
        let mut summary = crate::ledger_view::summary(&self.kernel_db().lock(), row)?;
        self.kernel().conceal_ask_body_for_kj(&mut summary);
        Ok(summary.description)
    }

    /// A context wait that ended on an ask the waiter reviews: the usual
    /// report plus the ask and the two commands that act on it.
    fn ask_report(
        &self, target: kaijutsu_types::ContextId, blocks: &[BlockSnapshot], since_idx: Option<usize>,
        parsed: &WaitArgs, ask: approval_ledger::types::ApprovalRow, started: std::time::Instant,
    ) -> KjResult {
        let id = ask.request_id.clone();
        let full_description = match self.concealed_ask_description(&ask) {
            Ok(description) => description,
            Err(e) => return KjResult::Err(format!("kj wait: {e}")),
        };
        let description = full_description.lines().next().unwrap_or("").to_string();
        let report = self.wait_report(target, blocks, since_idx, parsed, "ask",
            Some(format!("{id}: {description}")), None, "ledger", started);
        let KjResult::Ok { message, content_type, ephemeral, data } = report else { return report };
        let mut data = data.expect("wait_report always carries data");
        data["ask"] = serde_json::json!({ "request_id": id, "description": full_description });
        KjResult::Ok {
            message: format!("{message}\nask for you: kj ledger show '{id}', then kj ledger allow '{id}' or kj ledger deny '{id}'"),
            content_type, ephemeral, data: Some(data),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_report(
        &self,
        target: kaijutsu_types::ContextId,
        blocks: &[BlockSnapshot],
        since_idx: Option<usize>,
        parsed: &WaitArgs,
        status: &str,
        detail: Option<String>,
        output_block_id: Option<String>,
        resolved_by: &str,
        started: std::time::Instant,
    ) -> KjResult {
        let (tail, omitted) = build_tail(
            blocks,
            since_idx,
            parsed.include,
            parsed.max_blocks,
            parsed.max_bytes,
        );
        // The cursor is the last block in the whole log, not the last one the
        // filter admitted: a caller paging with `--since` must not re-read the
        // blocks its filter skipped.
        let cursor = blocks.last().map(|b| b.id.to_key());
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let verdict = done_verdict(blocks, since_idx);
        let mut lines = vec![match &detail {
            Some(d) => format!(
                "context {} — {status} ({d}) in {:.1}s",
                target.short(),
                elapsed_ms as f64 / 1000.0
            ),
            None => format!(
                "context {} — {status} in {:.1}s",
                target.short(),
                elapsed_ms as f64 / 1000.0
            ),
        }];
        if resolved_by == "timeout" {
            lines.push("Timeout reached.".into());
        }
        if let Some((status, feedback)) = &verdict {
            lines.push(format!("done: {status} — {feedback}"));
        }
        for entry in &tail {
            let kind = entry["kind"].as_str().unwrap_or("?");
            let text = entry["content"].as_str().unwrap_or("");
            let first = text.lines().next().unwrap_or("");
            let (clipped, _) = truncate_at_bytes(first, 160);
            lines.push(format!("  [{kind}] {clipped}"));
        }
        if omitted > 0 {
            lines.push(format!("  ({omitted} earlier blocks omitted)"));
        }
        if let Some(c) = &cursor {
            lines.push(format!("cursor: {c}"));
        }

        KjResult::Ok {
            message: lines.join("\n"),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(serde_json::json!({
                "context_id": target.to_hex(),
                "status": status,
                "detail": detail,
                "output_block_id": output_block_id,
                "resolved_by": resolved_by,
                "done": verdict.map(|(status, feedback)| serde_json::json!({"status": status, "feedback": feedback})),
                "cursor": cursor,
                "blocks": tail,
                "omitted": omitted,
                "elapsed_ms": elapsed_ms,
            })),
        }
    }
}

// Verb class: kj/effect.rs
impl Classify for WaitArgs {
    fn effect(&self) -> Effect {
        // Parks on the flow bus and re-reads the durable log; writes nothing.
        Effect::Read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_accepts_bare_seconds_explicit_s_and_the_ledger_since_grammar() {
        assert_eq!(parse_timeout_seconds("0"), Ok(0));
        assert_eq!(parse_timeout_seconds("0s"), Ok(0));
        assert_eq!(parse_timeout_seconds("120"), Ok(120));
        assert_eq!(parse_timeout_seconds("90s"), Ok(90));
        assert_eq!(parse_timeout_seconds("20m"), Ok(1200));
        assert_eq!(parse_timeout_seconds("2h"), Ok(7200));
        assert_eq!(parse_timeout_seconds("7d"), Ok(604800));
    }

    #[test]
    fn timeout_rejects_garbage_loudly() {
        assert!(parse_timeout_seconds("").is_err());
        assert!(parse_timeout_seconds("5x").is_err());
        assert!(parse_timeout_seconds("-1").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_budget_honors_an_explicit_short_timeout_and_clamps_to_the_shell_deadline() {
        let inv = crate::invocation::Invocation::new(
            kaijutsu_types::PrincipalId::new(),
            Some(kaijutsu_types::ContextId::new()),
            kaijutsu_types::SessionId::new(),
        );
        let now = Instant::now();
        let far = KjCaller::new(inv.clone().with_shell_deadline(Some(now + Duration::from_secs(10))));
        assert_eq!(wait_budget(3, &far), Duration::from_secs(3), "an explicit shorter timeout wins");
        let near = KjCaller::new(inv.clone().with_shell_deadline(Some(now + Duration::from_secs(2))));
        assert_eq!(
            wait_budget(120, &near),
            Duration::from_secs(2) - SHELL_DEADLINE_MARGIN,
            "a longer request clamps below the shared shell deadline"
        );
        let unclamped = KjCaller::new(inv);
        assert_eq!(wait_budget(120, &unclamped), Duration::from_secs(120));
    }

    /// The actual live bug: `kj wait --timeout 20m` used to be refused with
    /// "invalid digit found in string" because the clap field was a bare
    /// `u64`.
    #[test]
    fn wait_args_parses_a_ledger_style_timeout() {
        let parsed = WaitArgs::try_parse_from(["--timeout", "20m"]).expect("20m must parse");
        assert_eq!(parsed.timeout, 1200);
    }

    #[test]
    fn wait_accepts_one_explicit_work_handle() {
        for selector in ["--operation", "--ask", "--job"] {
            assert!(WaitArgs::try_parse_from([selector, "1", "--timeout", "0"]).is_ok());
        }
        assert!(WaitArgs::try_parse_from(["--ask", "1", "--operation", "2"]).is_err());
        assert!(WaitArgs::try_parse_from(["--job", "1", "--since", "block"]).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_wait_is_scoped_and_parks_after_five_checks() {
        let d = test_dispatcher().await;
        let caller = registered_caller(&d);
        let invalid = d.dispatch(&[s("wait"), s("--adaptive")], &caller).await;
        assert!(invalid.message().contains("--from or --topic"));
        let posted = d.dispatch(&[s("board"), s("post"), s("."), s("--title"), s("Queue"), s("first")], &caller).await;
        let data = data_of(&posted);
        let topic = data["short_id"].as_str().unwrap();
        let start = Instant::now();
        let result = d.dispatch(&[s("wait"), s("--topic"), s(topic), s("--after"), s("1"),
            s("--adaptive"), s("--timeout"), s("1h")], &caller).await;
        assert_eq!(data_of(&result)["reason"], "timeout");
        assert_eq!(start.elapsed(), Duration::from_secs(3000));
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_wait_respects_default_and_earlier_explicit_deadlines() {
        let d = test_dispatcher().await;
        let (_, _, _, receiver) = drift_fixture(&d);
        for (timeout, seconds) in [(None, 120), (Some("17s"), 17), (Some("3m"), 180)] {
            let mut args = vec![s("wait"), s("--from"), s(TEST_PERFORMER), s("--adaptive")];
            if let Some(value) = timeout {
                args.extend([s("--timeout"), s(value)]);
            }
            let start = Instant::now();
            let result = d.dispatch(&args, &receiver).await;
            assert_eq!(data_of(&result)["status"], "timeout");
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn timer_is_bounded_and_exclusive() {
        for value in ["1", "3600"] {
            assert!(WaitArgs::try_parse_from(["--timer", value]).is_ok());
        }
        for value in ["0", "3601", "1s", "-1", "1.5"] {
            assert!(WaitArgs::try_parse_from(["--timer", value]).is_err());
        }
        for flag in ["--operation", "--ask", "--job", "--from", "--topic", "--since", "--timeout", "--max-blocks", "--max-bytes"] {
            assert!(WaitArgs::try_parse_from(["--timer", "1", flag, "1"]).is_err(), "{flag}");
        }
        assert!(WaitArgs::try_parse_from(["--timer", "1", "--include", "text"]).is_err());
        assert!(WaitArgs::try_parse_from(["--timer", "1", "target"]).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn timer_finishes_once_or_cancels() {
        let d = test_dispatcher().await;
        let caller = registered_caller(&d);
        let args = [s("wait"), s("--timer"), s("60")];
        let start = Instant::now();
        let result = d.dispatch(&args, &caller).await;
        assert_eq!(data_of(&result), serde_json::json!({"kind":"timer", "status":"elapsed", "seconds":60}));
        assert_eq!(start.elapsed(), Duration::from_secs(60));
        let mut wait = std::pin::pin!(d.dispatch(&args, &caller));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        caller.cancel.cancel();
        assert_eq!(wait.await.message(), "kj wait: cancelled");
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    #[test]
    fn selection_wait_accepts_only_its_own_controls() {
        assert!(WaitArgs::try_parse_from(["--on", "@actors", "--timeout", "0", "--since", "cursor"]).is_ok());
        for (flag, value) in [("--operation", "id"), ("--ask", "id"), ("--job", "1"),
            ("--from", "worker"), ("--topic", "./guide"), ("--timer", "1"),
            ("--include", "text"), ("--max-blocks", "20"), ("--max-bytes", "2048")]
        {
            assert!(WaitArgs::try_parse_from(["--on", "@actors", flag, value]).is_err(), "{flag}");
        }
        for value in ["--adaptive", "other-context"] {
            assert!(WaitArgs::try_parse_from(["--on", "@actors", value]).is_err(), "{value}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn selection_wait_cancels_and_releases_its_subscriptions() {
        let d = test_dispatcher().await;
        let caller = registered_caller(&d);
        let args = [s("wait"), s("--on"), s("@actors"), s("--timeout"), s("60")];
        let flows = d.kernel().ledger_flows();
        let before = flows.topic_subscribers("ledger.changed");
        let mut wait = std::pin::pin!(d.dispatch(&args, &caller));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert_eq!(flows.topic_subscribers("ledger.changed"), before + 1);
        caller.cancel.cancel();
        assert_eq!(wait.await.message(), "kj wait: cancelled");
        assert_eq!(flows.topic_subscribers("ledger.changed"), before);
    }

    #[tokio::test(start_paused = true)]
    async fn topic_wait_cancels_and_releases_its_subscription() {
        let d = test_dispatcher().await;
        let caller = registered_caller(&d);
        let posted = d.dispatch(&[s("board"), s("post"), s("."), s("--title"), s("Guide"), s("first")], &caller).await;
        assert!(posted.is_ok(), "{}", posted.message());
        let args = [s("wait"), s("--topic"), s("./guide"), s("--after"), s("1"), s("--timeout"), s("60")];
        let flows = d.kernel().block_flows();
        let before = flows.topic_subscribers("block.inserted");
        let mut wait = std::pin::pin!(d.dispatch(&args, &caller));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert_eq!(flows.topic_subscribers("block.inserted"), before + 1);
        caller.cancel.cancel();
        assert_eq!(wait.await.message(), "kj wait: cancelled");
        assert_eq!(flows.topic_subscribers("block.inserted"), before);
    }

    #[test]
    fn correspondence_wait_uses_a_character_and_its_own_cursor() {
        let parsed = WaitArgs::try_parse_from(["--from", "sender", "--since", "cursor", "--timeout", "4m"]).unwrap();
        assert_eq!(parsed.from.as_deref(), Some("sender"));
        assert_eq!(parsed.since.as_deref(), Some("cursor"));
        assert_eq!(parsed.timeout, 240);
        for selector in ["--operation", "--ask", "--job"] {
            assert!(WaitArgs::try_parse_from(["--from", "sender", selector, "1"]).is_err());
        }
        assert!(WaitArgs::try_parse_from(["--from", "sender", "other-context"]).is_err());
        assert!(WaitArgs::try_parse_from(["--from", "sender", "--topic", "owner/board/topic"]).is_err());
        assert!(WaitArgs::try_parse_from(["--from", "sender", "--after", "0"]).is_err());
        assert!(WaitArgs::try_parse_from(["--topic", "owner/board/topic", "--since", "cursor"]).is_err());
        let topic = WaitArgs::try_parse_from(["--topic", "owner/board/topic", "--after", "7"]).unwrap();
        assert_eq!(topic.after, Some(7));
    }

    #[tokio::test]
    async fn a_fresh_correspondence_wait_reports_timeout_with_a_cursor() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("waiter"), None, PrincipalId::new());
        let help = d.dispatch(&[s("wait"), s("--help")], &caller_with_context(ctx)).await;
        for flag in ["--from", "--since", "--timeout", "--topic", "--after", "--timer"] {
            assert!(help.message().contains(flag), "{}", help.message());
        }
        let r = d.dispatch(&[s("wait"), s("--from"), s(TEST_PERFORMER), s("--timeout"), s("0")],
            &performer_caller(&d, ctx)).await;
        let data = data_of(&r);
        assert_eq!(data["status"], "timeout");
        assert!(data["cursor"].is_string());
        assert!(data.get("body").is_none());
    }

    fn drift_wait(cursor: Option<&str>, timeout: &str) -> Vec<String> {
        let mut args = vec![s("wait"), s("--from"), s(TEST_PERFORMER), s("--timeout"), s(timeout)];
        if let Some(cursor) = cursor { args.extend([s("--since"), s(cursor)]); }
        args
    }

    fn drift_fixture(d: &KjDispatcher) -> (ContextId, ContextId, PrincipalId, KjCaller) {
        let sender = seed_test_performer(&d.kernel_db().lock());
        let source = register_context(d, Some("source"), None, sender);
        let target = register_context(d, Some("target"), None, PrincipalId::new());
        seed(d, target, sender, &[]);
        (source, target, sender, performer_caller(d, target))
    }

    #[tokio::test]
    async fn drift_wait_resumes_between_calls_without_consuming_and_matches_the_author() {
        let d = test_dispatcher().await;
        let (source, target, sender, receiver) = drift_fixture(&d);
        let no_cursor = d.dispatch(&drift_wait(None, "0"), &receiver).await;
        let start = data_of(&no_cursor);
        let cursor = start["cursor"].as_str().unwrap();
        let other = PrincipalId::new();
        let impostor_source = register_context(&d, Some("other-source"), None, other);
        let impostor = performer_caller_as(&d, impostor_source, other);
        let author = performer_caller_as(&d, source, sender);
        let send = [s("drift"), s("push"), s("target"), s("body with a newline\nand more")];
        let imitation = d.dispatch(&[s("drift"), s("push"), s("target"), s(TEST_PERFORMER)], &impostor).await;
        assert!(imitation.is_ok(), "{}", imitation.message());
        let skip = d.dispatch(&drift_wait(Some(cursor), "0"), &receiver).await;
        assert_eq!(data_of(&skip)["cursor"], cursor);
        assert_eq!(data_of(&skip)["status"], "timeout");
        let pushed = d.dispatch(&send, &author).await;
        assert!(pushed.is_ok(), "{}", pushed.message());
        let resumed = d.dispatch(&drift_wait(Some(cursor), "0"), &receiver).await;
        let data = data_of(&resumed);
        assert_eq!(data["body"], send[3]);
        assert!(resumed.message().ends_with(&send[3]));
        assert_eq!(data_of(&d.dispatch(&drift_wait(Some(cursor), "0"), &receiver).await), data);
        assert_eq!(data_of(&d.dispatch(&drift_wait(data["cursor"].as_str(), "0"), &receiver).await)["status"], "timeout");
        assert_eq!(data_of(&d.dispatch(&drift_wait(None, "0"), &receiver).await)["status"], "timeout");
        assert!(!d.dispatch(&drift_wait(Some(cursor), "0"), &author).await.is_ok());
        let outsider = d.dispatch(&drift_wait(Some(cursor), "0"), &caller_with_context(target)).await;
        assert!(
            !outsider.is_ok() && outsider.message().contains("not one this caller performs or owns"),
            "unexpected outsider response: {}",
            outsider.message()
        );
        assert!(!d.kernel().turn_in_flight(target));
    }

    #[tokio::test(start_paused = true)]
    async fn drift_wait_checks_delivery_when_deadline_and_event_are_both_ready() {
        let d = test_dispatcher().await;
        let (source, target, sender, receiver) = drift_fixture(&d);
        let args = drift_wait(None, "1");
        let mut wait = std::pin::pin!(d.dispatch(&args, &receiver));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        d.block_store().insert_delivered_drift_as(target, None, "before deadline", source, None,
            kaijutsu_types::DriftKind::Push, sender).unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(data_of(&wait.await)["body"], "before deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn drift_wait_receives_after_subscription_and_recovers_a_flow_gap() {
        for overflow in [false, true] {
            let d = test_dispatcher_with_block_flows(4).await;
            let (source, target, sender, receiver) = drift_fixture(&d);
            let args = drift_wait(None, "4m");
            let mut wait = std::pin::pin!(d.dispatch(&args, &receiver));
            assert!(futures::poll!(wait.as_mut()).is_pending());
            if overflow {
                let flows = d.kernel().block_flows();
                for version in 1..=(flows.capacity() as u64 + 1) {
                    flows.publish(BlockFlow::StatusChanged {
                        context_id: target, block_id: BlockId::new(target, sender, 1),
                        status: Status::Done, version, source: crate::flows::OpSource::Local,
                    });
                }
            }
            d.block_store().insert_delivered_drift_as(target, None, "after subscribe", source, None,
                kaijutsu_types::DriftKind::Push, sender).unwrap();
            assert_eq!(data_of(&wait.await)["body"], "after subscribe");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn drift_wait_times_out_and_cancels_without_leaving_a_subscriber() {
        let d = test_dispatcher().await;
        let (_, _, _, receiver) = drift_fixture(&d);
        let flows = d.kernel().block_flows();
        let before = flows.topic_subscribers("block.inserted");
        let args = drift_wait(None, "4m");
        let mut wait = std::pin::pin!(d.dispatch(&args, &receiver));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert_eq!(flows.topic_subscribers("block.inserted"), before + 1);
        receiver.cancel.cancel();
        assert_eq!(wait.await.message(), "kj wait: cancelled");
        assert_eq!(flows.topic_subscribers("block.inserted"), before);

        let receiver = performer_caller(&d, receiver.inv.context_id.unwrap());
        let began = Instant::now();
        let timeout = d.dispatch(&args, &receiver).await;
        assert_eq!(began.elapsed(), Duration::from_secs(240));
        assert!(timeout.message().starts_with("No drift from "));
        assert_eq!(data_of(&timeout)["status"], "timeout");
        assert_eq!(flows.topic_subscribers("block.inserted"), before);
    }

    #[tokio::test]
    async fn drift_wait_only_reports_delivered_and_currently_visible_blocks() {
        use kaijutsu_types::DriftKind;
        let d = test_dispatcher().await;
        let (source, target, sender, receiver) = drift_fixture(&d);
        let store = d.block_store();
        let start = data_of(&d.dispatch(&drift_wait(None, "0"), &receiver).await);
        let held = store.insert_held_drift_block_as(target, None, "late release", source, None, DriftKind::Push, sender).unwrap();
        let denied = store.insert_held_drift_block_as(target, None, "rejected", source, None, DriftKind::Push, sender).unwrap();
        store.settle_held_drift(target, &denied, false).unwrap();
        store.insert_drift_block_as(target, None, None, "copied/internal", source, None, DriftKind::Push, Some(sender)).unwrap();
        let hidden = store.insert_delivered_drift_as(target, None, "curated out", source, None, DriftKind::Push, sender).unwrap();
        store.set_excluded(target, &hidden, true).unwrap();
        store.insert_delivered_drift_as(target, None, "notification", source, None, DriftKind::Notification, sender).unwrap();
        store.insert_delivered_drift_as(target, None, "visible now", source, None, DriftKind::Push, sender).unwrap();
        let first = data_of(&d.dispatch(&drift_wait(start["cursor"].as_str(), "0"), &receiver).await);
        assert_eq!(first["body"], "visible now");
        let waiting = d.dispatch(&drift_wait(first["cursor"].as_str(), "0"), &receiver).await;
        assert!(data_of(&waiting).get("body").is_none());
        // Neither the held nor the dismissed body reaches the text or the data before release.
        let said = format!("{}\n{}", waiting.message(), data_of(&waiting));
        assert!(!said.contains("late release") && !said.contains("rejected"), "{said}");
        // Release order, not insertion order, determines what resumes next.
        store.settle_held_drift(target, &held, true).unwrap();
        store.evict_for_test(target);
        let released = data_of(&d.dispatch(&drift_wait(first["cursor"].as_str(), "0"), &receiver).await);
        assert_eq!(released["body"], "late release");
        assert_eq!(released["block_id"], held.to_key());
        // It is delivered once: resuming from the new cursor does not repeat it.
        let again = d.dispatch(&drift_wait(released["cursor"].as_str(), "0"), &receiver).await;
        assert!(data_of(&again).get("body").is_none(), "{}", again.message());
    }

    /// The structured payload, or a panic naming what came back instead.
    fn data_of(r: &KjResult) -> serde_json::Value {
        match r {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("expected structured data, got: {}", other.message()),
        }
    }
    use kaijutsu_types::{BlockId, ContextId, PrincipalId};

    /// A snapshot with just the fields the wait predicates read.
    fn snap(role: Role, kind: BlockKind, status: Status, content: &str) -> BlockSnapshot {
        let mut b = kaijutsu_types::BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), 0),
            kind,
        )
        .build();
        b.role = role;
        b.status = status;
        b.content = content.to_string();
        b
    }

    fn user(content: &str) -> BlockSnapshot {
        snap(Role::User, BlockKind::Text, Status::Done, content)
    }
    fn model(content: &str) -> BlockSnapshot {
        snap(Role::Model, BlockKind::Text, Status::Done, content)
    }

    fn done_pair(n: u64, content: &str, is_error: bool) -> [BlockSnapshot; 2] {
        let ctx = ContextId::new();
        let mut call = snap(Role::Model, BlockKind::ToolCall, Status::Done, "{}");
        call.id = BlockId::new(ctx, PrincipalId::new(), n);
        call.tool_name = Some("done".into());
        let mut result = snap(Role::Tool, BlockKind::ToolResult, Status::Done, content);
        result.tool_call_id = Some(call.id);
        result.is_error = is_error;
        [call, result]
    }

    /// A driver reads how the task ended from the last successful `done`
    /// after its seed, not from an earlier task or a refused call.
    #[test]
    fn the_verdict_is_the_last_successful_done_after_the_seed() {
        let [old_call, old_result] = done_pair(1, "gave_up: earlier task", false);
        let [bad_call, bad_result] = done_pair(2, "done: the feedback is empty", true);
        let [call, result] = done_pair(3, "blocked: needs the deploy key", false);
        let blocks = vec![old_call, old_result, user("next task"), bad_call, bad_result, call, result, model("waiting")];
        assert_eq!(done_verdict(&blocks, Some(2)), Some(("blocked".into(), "needs the deploy key".into())));
        assert_eq!(done_verdict(&blocks[..5], Some(2)), None, "a refused done is no verdict");
        assert_eq!(done_verdict(&blocks[..2], None), Some(("gave_up".into(), "earlier task".into())));
    }

    /// The anchor must skip the model AND tool blocks a turn produces — a tool
    /// result is not a new seed, and anchoring on one would let the very next
    /// model block resolve the wait mid-turn.
    #[test]
    fn anchor_is_the_last_turn_input_not_the_last_tool_block() {
        let blocks = vec![
            user("first"),
            model("answer"),
            user("second"),
            snap(Role::Tool, BlockKind::ToolResult, Status::Done, "out"),
        ];
        assert_eq!(derive_anchor(&blocks), Some(2));
    }

    #[test]
    fn a_seed_with_no_model_answer_has_not_run() {
        let blocks = vec![user("do the thing")];
        assert!(!turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));
    }

    /// Live bug: a settlement trace after the model's output (or an empty
    /// thinking block before it) is a turn epilogue, not a new seed. Anchoring
    /// on it hides the model block and an idle context times out as `running`.
    #[test]
    fn trailing_system_trace_after_the_answer_keeps_the_anchor_on_the_seed() {
        let blocks = vec![
            user("do the thing"),
            model("done"),
            snap(Role::Model, BlockKind::Thinking, Status::Done, ""),
            snap(Role::System, BlockKind::Trace, Status::Done, "S10 notify [ok]"),
        ];
        assert_eq!(derive_anchor(&blocks), Some(0));
        assert!(turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));
    }

    /// Live bug: a failed turn can leave only a stream error and turn-end
    /// notice after the seed — no model block at all. Those are epilogues the
    /// turn wrote, and their presence proves the turn ran.
    #[test]
    fn failed_turn_error_and_notice_are_epilogues_not_a_new_seed() {
        let blocks = vec![
            user("go"),
            model("partial answer"),
            snap(Role::System, BlockKind::Error, Status::Error, "stream error: broke"),
            snap(Role::System, BlockKind::Notification, Status::Done, "[The previous turn failed before it finished]"),
        ];
        assert_eq!(derive_anchor(&blocks), Some(0));
        assert!(turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));

        let no_reply = vec![
            user("go"),
            snap(Role::System, BlockKind::Error, Status::Error, "stream error: broke"),
            snap(Role::System, BlockKind::Notification, Status::Done, "[The previous turn failed before it finished]"),
        ];
        assert_eq!(derive_anchor(&no_reply), Some(0));
        assert!(turn_ran_and_settled(&no_reply, derive_anchor(&no_reply), false));
    }

    #[test]
    fn not_in_flight_with_a_model_block_after_the_floor_is_completed() {
        let blocks = vec![user("do the thing"), model("done")];
        assert!(turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));
    }

    /// The ran-guard's whole job: a settled context whose model block predates
    /// the seed must not read as a finished turn.
    #[test]
    fn a_previous_turns_answer_does_not_satisfy_a_fresh_seed() {
        let blocks = vec![user("first"), model("answer"), user("second")];
        assert!(!turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));
    }

    /// `--since` floors the ran-guard so a seedless `kj drive` is waitable:
    /// without the floor the previous turn's model block resolves it instantly.
    #[test]
    fn since_floors_the_ran_guard_when_no_fresh_seed_exists() {
        let blocks = vec![user("first"), model("answer")];
        assert!(
            turn_ran_and_settled(&blocks, derive_anchor(&blocks), false),
            "anchor alone sees the old answer"
        );
        assert!(
            !turn_ran_and_settled(&blocks, Some(1), false),
            "a cursor past the old answer must not resolve"
        );
    }

    /// The regression test for the actual live bug: a Model block already
    /// sits after the anchor and nothing in the log is `Running` — the old
    /// block-status inference (`turn_is_idle`, now deleted) read exactly this
    /// shape as a finished turn. It is the ordinary gap between a tool result
    /// landing and the model's next block appearing (an LLM round trip), and
    /// the turn is still in flight, so it must not settle.
    #[test]
    fn a_turn_in_flight_is_not_settled_even_with_nothing_running() {
        let blocks = vec![
            user("go"),
            model("Still compiling. Polling again:"),
            snap(Role::Tool, BlockKind::ToolCall, Status::Done, "call"),
            snap(Role::Tool, BlockKind::ToolResult, Status::Done, "result"),
        ];
        assert!(!turn_ran_and_settled(&blocks, derive_anchor(&blocks), true));
    }

    /// The orphaned-block fix, for free: a block left `Running` forever by a
    /// killed or timed-out tool call used to poison every future wait on this
    /// context (block status never returns to idle on its own). Liveness now
    /// comes from the turn registry, so once the turn is not in flight the
    /// stale `Running` block no longer blocks the verdict.
    #[test]
    fn an_orphaned_running_block_does_not_block_the_verdict_once_not_in_flight() {
        let blocks = vec![
            user("go"),
            model("partial"),
            snap(Role::Tool, BlockKind::ToolCall, Status::Running, ""),
        ];
        assert!(turn_ran_and_settled(&blocks, derive_anchor(&blocks), false));
    }

    #[test]
    fn the_text_filter_drops_tool_traffic_and_all_keeps_it() {
        let blocks = vec![
            user("go"),
            snap(Role::Tool, BlockKind::ToolCall, Status::Done, "call"),
            model("answer"),
        ];
        let (tail, _) = build_tail(&blocks, None, TailFilter::Text, 20, 2048);
        assert_eq!(tail.len(), 2, "the tool call is filtered out");
        let (tail, _) = build_tail(&blocks, None, TailFilter::All, 20, 2048);
        assert_eq!(tail.len(), 3);
    }

    /// The cap keeps the NEWEST blocks. Keeping the first N would hand a caller
    /// the opening of a turn and hide the conclusion it asked for.
    #[test]
    fn the_cap_keeps_the_newest_blocks_and_counts_what_it_dropped() {
        let blocks = vec![model("one"), model("two"), model("three")];
        let (tail, omitted) = build_tail(&blocks, None, TailFilter::Text, 2, 2048);
        assert_eq!(omitted, 1);
        assert_eq!(tail[0]["content"], "two");
        assert_eq!(tail[1]["content"], "three");
    }

    #[test]
    fn since_excludes_everything_at_or_before_the_cursor() {
        let blocks = vec![model("one"), model("two"), model("three")];
        let (tail, _) = build_tail(&blocks, Some(0), TailFilter::Text, 20, 2048);
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0]["content"], "two");
    }

    /// A byte budget must never split a codepoint — the naive `&s[..max]` slice
    /// panics here.
    #[test]
    fn truncation_floors_to_a_character_boundary() {
        let s = "日本語のテキスト";
        let (kept, truncated) = truncate_at_bytes(s, 7);
        assert!(truncated);
        assert!(s.starts_with(kept));
        assert!(kept.len() <= 7);
        assert_eq!(kept, "日本");
    }

    #[test]
    fn tail_entry_surfaces_stderr_when_content_is_empty() {
        let mut empty_with_stderr = snap(Role::Tool, BlockKind::ToolResult, Status::Error, "");
        empty_with_stderr.stderr = Some("permission denied\ndetail line".into());
        let entry = tail_entry(&empty_with_stderr, 2048);
        assert_eq!(entry["content"], "permission denied\ndetail line");
        assert_eq!(entry["truncated"], false);

        let truncated_entry = tail_entry(&empty_with_stderr, 10);
        assert_eq!(truncated_entry["content"], "permission");
        assert_eq!(truncated_entry["truncated"], true);

        let mut content_and_stderr = snap(Role::Tool, BlockKind::ToolResult, Status::Done, "stdout wins");
        content_and_stderr.stderr = Some("warning on stderr".into());
        let entry = tail_entry(&content_and_stderr, 2048);
        assert_eq!(entry["content"], "stdout wins");
    }

    #[tokio::test]
    async fn wait_report_surfaces_stderr_for_empty_content_blocks() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("stderr-tail"), None, principal);
        let mut result_block = snap(Role::Tool, BlockKind::ToolResult, Status::Error, "");
        result_block.stderr = Some("script changed after judgment".into());
        let blocks = vec![user("run it"), result_block, model("done")];
        let args = WaitArgs::try_parse_from(["--include", "tools"]).unwrap();
        let report = d.wait_report(
            ctx,
            &blocks,
            None,
            &args,
            "completed",
            None,
            None,
            "log",
            std::time::Instant::now(),
        );
        let msg = report.message();
        assert!(msg.contains("[toolresult] script changed after judgment"), "{msg}");
        let data = data_of(&report);
        assert_eq!(data["blocks"][1]["content"], "script changed after judgment");
    }

    // ---- dispatcher-level tests: the park loop itself ----

    use crate::kj::test_helpers::*;

    /// Seed a context with a document and the given blocks, in order.
    fn seed(
        d: &KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        principal: PrincipalId,
        blocks: &[(Role, BlockKind, Status, &str)],
    ) {
        d.block_store()
            .create_document(ctx, crate::DocKind::Conversation, None)
            .unwrap();
        for (role, kind, status, content) in blocks {
            d.block_store()
                .insert_block_as(
                    ctx,
                    None,
                    None,
                    *role,
                    *kind,
                    content.to_string(),
                    *status,
                    ContentType::Plain,
                    Some(principal),
                )
                .unwrap();
        }
    }

    /// Park until `kj wait` has actually subscribed, so a test publish cannot
    /// race the subscription it is meant to be received by.
    async fn await_subscriber(d: &KjDispatcher, topic: &str) {
        for _ in 0..1000 {
            if d.kernel().turn_flows().topic_subscribers(topic) > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        panic!("kj wait never subscribed to {topic}");
    }

    #[tokio::test]
    async fn a_turn_that_already_finished_resolves_from_the_log_without_parking() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("child"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "do the thing"),
                (Role::Model, BlockKind::Text, Status::Done, "did it"),
            ],
        );
        let c = performer_caller(&d, ctx);

        let r = d.dispatch(&[s("wait")], &c).await;
        assert!(r.is_ok(), "wait failed: {}", r.message());
        let data = data_of(&r);
        assert_eq!(data["status"], "completed");
        assert_eq!(
            data["resolved_by"], "log",
            "no event was published, so the durable log must be what resolved it"
        );
        assert_eq!(data["blocks"].as_array().unwrap().len(), 2);
    }

    /// Live bug: a settled context whose log ends in an rc settlement trace
    /// after the model's answer must resolve at once, not park to `running`.
    #[tokio::test]
    async fn a_trailing_trace_after_the_answer_resolves_without_parking() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("traced"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "do the thing"),
                (Role::Model, BlockKind::Text, Status::Done, "did it"),
                (Role::Model, BlockKind::Thinking, Status::Done, ""),
                (Role::System, BlockKind::Trace, Status::Done, "S10 notify [ok]"),
            ],
        );
        let c = performer_caller(&d, ctx);

        let r = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            d.dispatch(&[s("wait"), s("--timeout"), s("5")], &c),
        )
        .await
        .expect("wait must resolve from the log without parking");
        assert!(r.is_ok(), "wait failed: {}", r.message());
        let data = data_of(&r);
        assert_eq!(data["status"], "completed");
        assert_eq!(data["resolved_by"], "log");
    }

    /// Live bug: an idle context whose last turn failed before replying leaves
    /// a system error and a turn-end notice. Waiting must resolve from them.
    #[tokio::test]
    async fn a_failed_turn_with_trailing_error_and_notice_resolves_without_parking() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("failed-tail"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "go"),
                (Role::System, BlockKind::Error, Status::Error, "stream error: provider fell over"),
                (
                    Role::System,
                    BlockKind::Notification,
                    Status::Done,
                    "[The previous turn failed before it finished]",
                ),
            ],
        );
        let c = performer_caller(&d, ctx);

        let r = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            d.dispatch(&[s("wait"), s("--timeout"), s("5")], &c),
        )
        .await
        .expect("wait must resolve from the log without parking");
        assert!(r.is_ok(), "wait failed: {}", r.message());
        let data = data_of(&r);
        assert_eq!(data["status"], "completed");
        assert_eq!(data["resolved_by"], "log");
    }

    /// Terminal events supply outcome details after the last lease settles.
    #[tokio::test]
    async fn a_completion_event_reports_its_detail_after_the_turn_settles() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("child"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "go"),
                (Role::Model, BlockKind::Text, Status::Running, "working"),
            ],
        );
        let turn_lease = d.kernel().turns().begin(ctx);
        let c = performer_caller(&d, ctx);

        let d2 = std::sync::Arc::clone(&d);
        let waiter = tokio::spawn(async move {
            d2.dispatch(&[s("wait"), s("--timeout"), s("30")], &c).await
        });

        await_subscriber(&d, "turn.completed").await;
        d.kernel()
            .turn_flows()
            .publish(crate::flows::TurnFlow::Completed {
                turn_id: kaijutsu_types::TurnId::new(),
                context_id: ctx,
                principal_id: principal,
                output_block_id: None,
                reason: crate::flows::TurnStopReason::EndTurn,
                origin: Default::default(),
            });
        drop(turn_lease);

        let r = waiter.await.unwrap();
        let data = data_of(&r);
        assert_eq!(data["status"], "completed");
        assert_eq!(data["resolved_by"], "event");
        assert_eq!(data["detail"], "EndTurn");
    }

    #[tokio::test]
    async fn a_terminal_event_does_not_finish_wait_while_another_turn_is_live() {
        for failed_first in [false, true] {
            let d = std::sync::Arc::new(test_dispatcher().await);
            let principal = PrincipalId::new();
            let context = register_context(&d, Some("overlapping-turns"), None, principal);
            seed(&d, context, principal, &[(Role::User, BlockKind::Text, Status::Done, "go")]);
            let first = d.kernel().turns().begin(context);
            let second = d.kernel().turns().begin(context);
            let caller = performer_caller(&d, context);
            let waiting = d.clone();
            let mut waiter = tokio::spawn(async move {
                waiting.dispatch(&[s("wait"), s("--timeout"), s("30")], &caller).await
            });
            await_subscriber(&d, "turn.completed").await;
            let event = if failed_first {
                crate::flows::TurnFlow::Failed { turn_id: first.id(), context_id: context, principal_id: principal,
                    error: "first failed".into(), origin: Default::default() }
            } else {
                crate::flows::TurnFlow::Completed { turn_id: first.id(), context_id: context, principal_id: principal,
                    output_block_id: None, reason: crate::flows::TurnStopReason::EndTurn, origin: Default::default() }
            };
            d.kernel().turn_flows().publish(event);
            drop(first);
            let early = tokio::time::timeout(std::time::Duration::from_millis(100), &mut waiter).await;
            assert!(early.is_err(), "one terminal event cannot finish a wait with another accepted turn");
            let last_id = second.id();
            drop(second);
            d.kernel().turn_flows().publish(crate::flows::TurnFlow::Failed {
                turn_id: last_id, context_id: context, principal_id: principal,
                error: "last turn failed".into(), origin: Default::default(),
            });
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.unwrap().unwrap();
            let data = data_of(&result);
            assert_eq!(data["status"], "failed");
            assert_eq!(data["detail"], "last turn failed");
            assert_eq!(data["resolved_by"], "event");
        }
    }

    /// A turn's completion is published before its deferred rotation settles.
    /// `kj wait` returns only once the settlement is over and the label moved.
    ///
    /// Falsified by a wait that looks only at the turn registry.
    #[tokio::test]
    async fn wait_does_not_return_while_a_deferred_rotation_settles() {
        use crate::runtime::turn_state::{PendingRotation, SignoffAsk};
        let d = std::sync::Arc::new(test_dispatcher().await);
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("rotating"), None, principal);
        seed(&d, context, principal, &[(Role::User, BlockKind::Text, Status::Done, "go")]);
        let turns = d.kernel().turns();
        let lease = turns.begin(context);
        turns.open_ingress(context, lease.id(), lease.interrupt());
        let reservation = turns.try_reserve_rotation(context).expect("reserve");
        let rotation = PendingRotation {
            predecessor: context, successor: ContextId::new(), name: "rotating".into(),
            principal, actor: principal, reviewer: None, session: kaijutsu_types::SessionId::new(),
            continue_successor: false,
        };
        assert!(matches!(turns.begin_rotation_signoff(context, reservation, rotation), SignoffAsk::Taken));
        let (_taken, settlement) = lease.take_rotation().expect("the turn takes its rotation");
        let completed = |lease_id| crate::flows::TurnFlow::Completed {
            turn_id: lease_id, context_id: context, principal_id: principal,
            output_block_id: None, reason: crate::flows::TurnStopReason::EndTurn, origin: Default::default(),
        };
        let event = completed(lease.id());
        drop(lease);

        let waiting = d.clone();
        let caller = performer_caller(&d, context);
        let waiter = tokio::spawn(async move {
            waiting.dispatch(&[s("wait"), s("--timeout"), s("30")], &caller).await
        });
        await_subscriber(&d, "turn.completed").await;
        d.kernel().turn_flows().publish(event);
        let mut waiter = waiter;
        let early = tokio::time::timeout(std::time::Duration::from_millis(300), &mut waiter).await;
        assert!(early.is_err(), "the wait returned while the rotation was still settling");
        drop(settlement);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.unwrap().unwrap();
        assert_eq!(data_of(&result)["status"], "completed");
    }

    #[tokio::test]
    async fn a_failed_turn_is_reported_as_failed_with_its_error() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("child"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "go"),
                (Role::Model, BlockKind::Text, Status::Running, ""),
            ],
        );
        let turn_lease = d.kernel().turns().begin(ctx);
        let c = performer_caller(&d, ctx);

        let d2 = std::sync::Arc::clone(&d);
        let waiter = tokio::spawn(async move {
            d2.dispatch(&[s("wait"), s("--timeout"), s("30")], &c).await
        });

        await_subscriber(&d, "turn.failed").await;
        d.kernel()
            .turn_flows()
            .publish(crate::flows::TurnFlow::Failed {
                turn_id: kaijutsu_types::TurnId::new(),
                context_id: ctx,
                principal_id: principal,
                error: "provider stream broke".to_string(),
                origin: Default::default(),
            });
        drop(turn_lease);

        let r = waiter.await.unwrap();
        let data = data_of(&r);
        assert_eq!(data["status"], "failed");
        assert_eq!(data["detail"], "provider stream broke");
    }

    /// A turn that never starts must return `running` at the deadline, not hang
    /// and not claim success.
    #[tokio::test]
    async fn a_terminated_subscription_keeps_polling_without_blocking_turn_completion() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("lost-turn-events"), None, principal);
        seed(&d, context, principal, &[
            (Role::User, BlockKind::Text, Status::Done, "go"),
            (Role::Model, BlockKind::Text, Status::Done, "captured"),
        ]);
        let lease = d.kernel().turns().begin(context);
        let waiting = d.clone();
        let caller = performer_caller(&d, context);
        let waiter = tokio::spawn(async move {
            waiting.dispatch(&[s("wait"), s("--timeout"), s("2")], &caller).await
        });
        await_subscriber(&d, "turn.completed").await;
        let unrelated = ContextId::new();
        assert!((0..100_000).any(|_| d.kernel().turn_flows().publish(crate::flows::TurnFlow::Failed {
            turn_id: kaijutsu_types::TurnId::new(), context_id: unrelated, principal_id: principal,
            error: "unrelated traffic".into(), origin: Default::default(),
        }) == 0), "the parked wait subscription must overflow");
        // The completion must get runtime time even with an already-closed bus.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        drop(lease);
        let result = tokio::time::timeout(std::time::Duration::from_secs(4), waiter).await.unwrap().unwrap();
        let data = data_of(&result);
        assert_eq!(data["status"], "completed");
        assert_eq!(data["resolved_by"], "log");
    }

    /// A pending ask in `ctx` performed by `actor` and reviewed by `reviewer`.
    fn pending_ask(d: &KjDispatcher, ctx: ContextId, actor: PrincipalId, reviewer: PrincipalId) -> String {
        let db = d.kernel_db().lock();
        approval_ledger::ask::create_ask(db.conn_for_ledger(), &approval_ledger::types::NewAsk {
            context_id: ctx.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: actor.as_bytes().to_vec(),
            origin: approval_ledger::types::Origin::ShellGate, instance: None, tool: None,
            hook_id: None, description: "shell_write: cargo check".into(), statements: vec![],
            authorized_label: None, rc_run_id: None, expires_at: None, options: vec![],
            signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
            continuation_epoch: None, env: vec![],
        }).unwrap()
    }

    /// A director waiting on its lane learns of the lane's ask for it at
    /// once, instead of waiting out the timeout while the lane is blocked.
    #[tokio::test]
    async fn an_ask_for_the_waiter_ends_a_context_wait() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("lane"), None, principal);
        seed(&d, ctx, principal, &[(Role::User, BlockKind::Text, Status::Done, "do the cleanup")]);
        let c = performer_caller(&d, ctx);
        let request_id = pending_ask(&d, ctx, PrincipalId::new(), c.inv.actor_id);

        let r = d.dispatch(&[s("wait"), s("--timeout"), s("5")], &c).await;
        let data = data_of(&r);
        assert_eq!(data["status"], "ask", "{}", r.message());
        assert_eq!(data["resolved_by"], "ledger");
        assert_eq!(data["ask"]["request_id"], request_id);
        assert_eq!(data["ask"]["description"], "shell_write: cargo check");
        assert!(r.message().contains(&format!("kj ledger show '{request_id}'")), "{}", r.message());
    }

    #[tokio::test]
    async fn ask_wait_names_the_decision_in_text() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("review"), None, PrincipalId::new());
        let c = performer_caller(&d, ctx);
        let request = pending_ask(&d, ctx, PrincipalId::new(), c.inv.actor_id);
        let args = [s("wait"), s("--ask"), request.clone(), s("--timeout"), s("0")];
        let open = d.dispatch(&args, &c).await;
        assert!(open.message().contains("running (pending)"), "{}", open.message());
        approval_ledger::decide::abandon(d.kernel_db().lock().conn_for_ledger(), &request, None).unwrap();
        let closed = d.dispatch(&args, &c).await;
        assert!(closed.message().contains("done (abandoned)"), "{}", closed.message());
    }

    #[tokio::test]
    async fn pending_prompt_yields_a_wait_without_advancing_its_cursor_or_consuming_work() {
        use crate::runtime::turn_state::{LiveInput, Wake};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("waiter"), None, principal);
        let other = register_context(&d, Some("worker"), None, principal);
        seed(&d, other, principal, &[
            (Role::User, BlockKind::Text, Status::Done, "start"),
            (Role::User, BlockKind::Text, Status::Done, "still unread"),
        ]);
        let cursor = d.block_store().block_snapshots(other).unwrap()[0].id.to_key();
        let turns = d.kernel().turns();
        let lease = turns.begin(ctx);
        turns.open_ingress(ctx, lease.id(), lease.interrupt());
        let mut caller = performer_caller(&d, ctx);
        caller.inv.bind_turn(lease.id(), Some(1));
        caller.inv.tool_call = Some(BlockId::new(ctx, caller.inv.actor_id, 1));
        let origin = caller.inv.bound_shell_origin().unwrap();
        caller.inv = caller.inv.with_shell_origin(Some(origin));
        seed(&d, ctx, principal, &[
            (Role::User, BlockKind::Text, Status::Done, "previous prompt"),
            (Role::User, BlockKind::Text, Status::Done, "undelivered prompt"),
        ]);
        let own = d.block_store().block_snapshots(ctx).unwrap();
        let input = LiveInput {
            block: own[1].id,
            wake: Wake::Submit { principal, session: caller.inv.session_id },
        };
        assert!(turns.offer_input(ctx, input.clone()));

        let wait = [s("wait"), s("worker"), s("--since"), cursor.clone(), s("--timeout"), s("1")];
        let result = d.dispatch(&wait, &caller).await;
        let data = data_of(&result);
        assert_eq!(data["resolved_by"], "input", "{}", result.message());
        assert_eq!(data["cursor"], cursor);
        assert_eq!(data["blocks"], serde_json::json!([]));
        assert!(!result.message().contains("still unread"));

        // A poll or a reviewable ask can win the race without turning a
        // pending prompt into a second copy in the model's tool result.
        let own_cursor = own[0].id.to_key();
        let own_wait = [s("wait"), s("--since"), own_cursor.clone(), s("--timeout"), s("0")];
        let snapshot = d.dispatch(&own_wait, &caller).await;
        let ask = pending_ask(&d, ctx, PrincipalId::new(), caller.inv.actor_id);
        let review = d.dispatch(&own_wait, &caller).await;
        for (report, reason) in [(snapshot, "timeout"), (review, "ledger")] {
            let data = data_of(&report);
            assert_eq!(data["resolved_by"], reason);
            assert!(!format!("{} {data}", report.message()).contains("undelivered prompt"), "{reason}: {data}");
            assert_eq!(data["cursor"], own_cursor);
        }
        let args = [s("wait"), s("--ask"), ask.clone(), s("--timeout"), s("1")];
        let data = data_of(&d.dispatch(&args, &caller).await);
        assert_eq!(data["resolved_by"], "input");
        assert_eq!(data["timed_out"], false);
        assert_eq!(data["state"]["status"], "pending");
        let mut poll = args.clone();
        poll[4] = s("0");
        assert_eq!(data_of(&d.dispatch(&poll, &caller).await)["timed_out"], true);
        approval_ledger::decide::abandon(d.kernel_db().lock().conn_for_ledger(), &ask, None).unwrap();
        assert_eq!(data_of(&d.dispatch(&args, &caller).await)["status"], "done");

        let jobs = d.kernel().context_job_manager(ctx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let job = jobs.register("echo complete".to_string(), rx).await;
        let args = [s("wait"), s("--job"), job.0.to_string(), s("--timeout"), s("1")];
        assert_eq!(data_of(&d.dispatch(&args, &caller).await)["resolved_by"], "input");
        tx.send(kaish_kernel::interpreter::ExecResult::success("complete")).unwrap();
        assert_eq!(jobs.wait(job).await.unwrap().text_out(), "complete");

        caller.cancel.cancel();
        assert!(!d.dispatch(&wait, &caller).await.is_ok());
        assert_eq!(turns.close_ingress(ctx, lease.id()), vec![input]);
    }

    #[tokio::test]
    async fn wait_help_distinguishes_a_prompt_from_work_completion() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("wait-help"), None, PrincipalId::new());
        let result = d.dispatch(&[s("wait"), s("--help")], &performer_caller(&d, ctx)).await;
        assert!(result.is_ok() && result.message().contains("resolved_by: input"), "{}", result.message());
    }

    /// An ask the waiter cannot answer does not end its wait.
    #[tokio::test]
    async fn an_ask_for_another_reviewer_does_not_end_a_context_wait() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("lane"), None, principal);
        seed(&d, ctx, principal, &[(Role::User, BlockKind::Text, Status::Done, "do the cleanup")]);
        let c = performer_caller(&d, ctx);
        pending_ask(&d, ctx, PrincipalId::new(), PrincipalId::new());

        let r = d.dispatch(&[s("wait"), s("--timeout"), s("1")], &c).await;
        let data = data_of(&r);
        assert_eq!(data["status"], "running");
        assert_eq!(data["resolved_by"], "timeout");
    }

    #[tokio::test]
    async fn an_unanswered_seed_times_out_to_running() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("child"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[(Role::User, BlockKind::Text, Status::Done, "nobody answers")],
        );
        let c = performer_caller(&d, ctx);

        let r = d
            .dispatch(&[s("wait"), s("--timeout"), s("1")], &c)
            .await;
        let data = data_of(&r);
        assert_eq!(data["status"], "running");
        assert_eq!(data["resolved_by"], "timeout");
    }

    /// A cursor the caller invented must fail loudly rather than silently
    /// reporting the whole log as if `--since` had been honored.
    #[tokio::test]
    async fn a_since_cursor_that_is_not_in_the_log_is_an_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("child"), None, principal);
        seed(
            &d,
            ctx,
            principal,
            &[
                (Role::User, BlockKind::Text, Status::Done, "go"),
                (Role::Model, BlockKind::Text, Status::Done, "done"),
            ],
        );
        let c = performer_caller(&d, ctx);

        let stranger = kaijutsu_types::BlockId::new(ContextId::new(), PrincipalId::new(), 7);
        let r = d
            .dispatch(&[s("wait"), s("--since"), s(&stranger.to_key())], &c)
            .await;
        assert!(!r.is_ok(), "an unknown cursor must not succeed");
        assert!(
            r.message().contains("not in this context's log"),
            "error should name the real problem, got: {}",
            r.message()
        );
    }

    fn register_operation(
        d: &KjDispatcher,
        context: ContextId,
        principal: PrincipalId,
        source: &str,
    ) -> crate::shell_operations::ShellOperationReceipt {
        d.block_store()
            .create_document(context, crate::DocKind::Conversation, None)
            .unwrap();
        let command = d.block_store().insert_block_as(
            context, None, None, Role::Tool, BlockKind::ToolCall, source.to_string(),
            Status::Running, ContentType::Plain, Some(principal),
        ).unwrap();
        let output = d.block_store().insert_block_as(
            context, Some(&command), Some(&command), Role::Tool, BlockKind::ToolResult,
            String::new(), Status::Running, ContentType::Plain, Some(principal),
        ).unwrap();
        d.kernel().shell_operations().register(
            context, principal, principal, command, output, source, None,
        ).unwrap()
    }

    #[tokio::test]
    async fn operation_wait_timeout_does_not_cancel_the_registered_job() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-timeout"), None, principal);
        let receipt = register_operation(&d, context, principal, "sleep 30");
        let manager = d.kernel().context_job_manager(context);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let job = manager.register("sleep 30".to_string(), receiver).await;
        manager.set_cancel_token(job, tokio_util::sync::CancellationToken::new()).await;
        d.kernel().shell_operations().attach_job(&receipt.operation_id, job, manager.clone()).unwrap();

        let result = d.dispatch(&[
            s("wait"), s("--operation"), receipt.operation_id.clone(), s("--timeout"), s("0"),
        ], &performer_caller(&d, context)).await;
        let data = data_of(&result);
        assert_eq!(data["status"], "running");
        assert_eq!(data["timed_out"], true);
        let job_state = manager.get(job).await.expect("wait must not remove or cancel the job");
        assert_eq!(job_state.status, kaish_kernel::scheduler::JobStatus::Running);

        sender.send(kaish_kernel::interpreter::ExecResult::success("settled"))
            .expect("the timeout must leave the job receiver intact");
        assert_eq!(manager.wait(job).await.expect("job still completes").text_out(), "settled");
    }

    #[tokio::test]
    async fn completed_operation_wait_is_repeatably_readable() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-repeat"), None, principal);
        let receipt = register_operation(&d, context, principal, "echo complete");
        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Done,
        );
        envelope.stdout = "complete".into();
        envelope.exit_code = Some(0);
        d.kernel().shell_operations().complete(&receipt.operation_id, envelope).unwrap();
        let args = [s("wait"), s("--operation"), receipt.operation_id.clone(), s("--timeout"), s("0")];
        let caller = performer_caller(&d, context);

        let first = data_of(&d.dispatch(&args, &caller).await);
        let second = data_of(&d.dispatch(&args, &caller).await);
        assert_eq!(first["status"], "done");
        assert_eq!(second["status"], "done");
        assert_eq!(first["state"]["envelope"]["stdout"], "complete");
        assert_eq!(second["state"], first["state"], "wait reads a durable result; it must not consume it");
    }

    #[test]
    fn last_bytes_starts_on_a_character_boundary() {
        assert_eq!(super::last_bytes("ab日本", 4), ("本", true));
        assert_eq!(super::last_bytes("ab", 4), ("ab", false));
    }

    /// The text a model reads carries the command's outcome and output, not
    /// just "done": the waiter is usually a model polling a background run.
    /// Falsified by rendering only `operation <id>: done`.
    #[tokio::test]
    async fn a_finished_operation_wait_reports_its_exit_and_output() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-output"), None, principal);
        let receipt = register_operation(&d, context, principal, "probe; exit 3");
        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Error,
        );
        envelope.stdout = format!("{}\nverdict: 3 failed", "x".repeat(100));
        envelope.stderr = "probe-err\n".into();
        envelope.exit_code = Some(3);
        d.kernel().shell_operations().complete(&receipt.operation_id, envelope).unwrap();

        let result = d.dispatch(&[
            s("wait"), s("--operation"), receipt.operation_id.clone(), s("--timeout"), s("0"),
            s("--max-bytes"), s("20"),
        ], &performer_caller(&d, context)).await;
        let text = result.message();
        assert!(text.contains("error, exit 3"), "names the outcome: {text}");
        assert!(text.contains("verdict: 3 failed"), "keeps the end of stdout, where a run's verdict is: {text}");
        assert!(text.contains("probe-err"), "carries stderr: {text}");
        assert!(!text.contains(&"x".repeat(30)), "truncates at --max-bytes: {text}");
        assert!(text.contains("the last 20 of"), "says it truncated: {text}");
        assert_eq!(data_of(&result)["status"], "done", "the wait itself settled");
    }

    #[test]
    fn brief_is_only_for_operation_waits_and_excludes_output_options() {
        let help = WaitArgs::try_parse_from(["--help"]).unwrap_err().to_string();
        assert!(help.contains("--brief") && help.contains("without command text"), "{help}");
        assert!(WaitArgs::try_parse_from(["--brief"]).is_err());
        for (flag, value) in [("--on", "@actors"), ("--from", "worker"), ("--topic", "topic"),
            ("--ask", "id"), ("--job", "1"), ("--timer", "1"), ("--since", "cursor")]
        {
            assert!(WaitArgs::try_parse_from(["--brief", flag, value]).is_err(), "{flag}");
        }
        assert!(WaitArgs::try_parse_from(["--brief", "--operation", "id", "--max-bytes", "12"]).is_err());
    }

    #[tokio::test]
    async fn brief_operation_wait_never_infers_success_from_a_missing_exit_code() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("wait-no-exit"), None, principal);
        let receipt = register_operation(&d, context, principal, "probe");
        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Error,
        );
        envelope.error = Some("diagnostic-marker".into());
        d.kernel().shell_operations().complete(&receipt.operation_id, envelope).unwrap();
        let result = d.dispatch(&[
            s("wait"), s("--operation"), receipt.operation_id, s("--brief"), s("--timeout"), s("0"),
        ], &performer_caller(&d, context)).await;
        assert!(result.message().contains("error, no exit code"), "{}", result.message());
        assert!(result.message().contains("read the full receipt"));
        let data = data_of(&result);
        assert_eq!(data["state"]["envelope"]["has_error"], true);
        assert!(data["state"]["envelope"]["exit_code"].is_null());
        assert!(!data.to_string().contains("diagnostic-marker"));
    }

    #[tokio::test]
    async fn operation_wait_cannot_read_another_contexts_receipt() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let owner_context = register_context(&d, Some("wait-owner"), None, principal);
        let other_context = register_context(&d, Some("wait-other"), None, principal);
        let receipt = register_operation(&d, owner_context, principal, "echo private");
        let result = d.dispatch(&[
            s("wait"), s("--operation"), receipt.operation_id, s("--timeout"), s("0"),
        ], &performer_caller(&d, other_context)).await;
        assert!(!result.is_ok(), "an operation receipt must remain context-scoped");
        assert!(result.message().contains("not found in context"), "wrong-context error: {}", result.message());
    }

    #[test]
    fn truncation_leaves_short_text_alone() {
        let (kept, truncated) = truncate_at_bytes("short", 2048);
        assert_eq!(kept, "short");
        assert!(!truncated);
    }
}
