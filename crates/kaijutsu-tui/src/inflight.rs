//! Fixed-height in-flight strip row naming unsettled tool calls (running
//! elapsed time or waiting ask id/age) and live HUD status.
//! Pure over blocks, open asks, HUD state, and `now_millis`.

use std::collections::BTreeMap;
use std::time::Duration;

use kaijutsu_types::{AskSummary, BlockId, BlockKind, BlockSnapshot, Status};
use ratatui::text::{Line, Span};
use crate::width::{clip_cols, display_width};

use crate::present::Palette;

/// What one unsettled tool call is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Doing {
    /// The tool is running, or was just authored and has no result yet.
    Running,
    /// A gate holds it: the ask's id when the result text names one.
    Waiting { ask: Option<String> },
}

/// One strip entry: the call's tool name, a short argument, what it is
/// doing, and how long since the call was authored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub tool: String,
    pub arg: String,
    pub doing: Doing,
    pub age: Duration,
}

/// Whether `block` belongs to the strip rather than the stream: an
/// unsettled `ToolCall`, or a `ToolResult` a gate is holding. A `Running`
/// result stays in the stream so its output streams on screen.
pub fn takes_from_stream(block: &BlockSnapshot) -> bool {
    if crate::render::is_settled(block) {
        return false;
    }
    match block.kind {
        BlockKind::ToolCall => true,
        BlockKind::ToolResult => block.status == Status::Waiting,
        _ => false,
    }
}

/// The open asks keyed by the tool-call block that raised them, each to its
/// request id. The strip names an ask through this join, never through the
/// gate's result text. An ask raised by no tool call is absent; of two asks
/// on one call the older is kept.
pub fn ask_index(open: &BTreeMap<String, AskSummary>) -> BTreeMap<BlockId, String> {
    let mut by_age: Vec<&AskSummary> = open.values().filter(|ask| ask.tool_call_block_id.is_some()).collect();
    by_age.sort_by(|a, b| (a.created_at_ms, &a.request_id).cmp(&(b.created_at_ms, &b.request_id)));
    let mut index = BTreeMap::new();
    for ask in by_age {
        if let Some(call) = ask.tool_call_block_id {
            index.entry(call).or_insert_with(|| ask.request_id.clone());
        }
    }
    index
}

/// The strip's entries from a context's unsettled blocks, in document
/// order. A waiting result refines its call's entry through `tool_call_id`;
/// a waiting result whose call already settled (or was never seen) is an
/// entry of its own. `asks` joins a call's block id to its open ask
/// ([`ask_index`]).
pub fn entries<'a>(
    blocks: impl Iterator<Item = &'a BlockSnapshot>,
    now_millis: u64,
    asks: &BTreeMap<BlockId, String>,
) -> Vec<Entry> {
    let mut out: Vec<(Option<BlockId>, Entry)> = Vec::new();
    for block in blocks {
        if !takes_from_stream(block) {
            continue;
        }
        let age = Duration::from_millis(now_millis.saturating_sub(block.created_at));
        match block.kind {
            BlockKind::ToolCall => {
                let arg = kaijutsu_present::kaish::split_tool_summary(block.summary.as_deref())
                    .0
                    .map(|g| kaijutsu_present::kaish::ellipsize_cols(g, MAX_ARG))
                    .unwrap_or_else(|| {
                        kaijutsu_present::kaish::tier0_tool_gloss(
                            block.tool_name.as_deref(),
                            block.tool_input.as_deref(),
                            MAX_ARG,
                        )
                        .text
                    });
                out.push((
                    Some(block.id),
                    Entry {
                        tool: tool_label(block),
                        arg,
                        doing: if block.status == Status::Waiting || asks.contains_key(&block.id) {
                            Doing::Waiting { ask: asks.get(&block.id).cloned() }
                        } else {
                            Doing::Running
                        },
                        age,
                    },
                ));
            }
            BlockKind::ToolResult => {
                let doing = Doing::Waiting { ask: block.tool_call_id.and_then(|call| asks.get(&call).cloned()) };
                match block.tool_call_id.and_then(|call| out.iter_mut().find(|(id, _)| *id == Some(call))) {
                    Some((_, entry)) => entry.doing = doing,
                    None => out.push((
                        None,
                        Entry {
                            tool: tool_label(block),
                            arg: short_arg(&block.content),
                            doing,
                            age,
                        },
                    )),
                }
            }
            _ => {}
        }
    }
    out.into_iter().map(|(_, e)| e).collect()
}

/// How long one animation step lasts: the spinner turns and the running
/// region's ground breathes one step per `PHASE_MILLIS`.
pub const PHASE_MILLIS: u64 = 250;
/// Steps per cycle — the spinner's four glyphs.
pub const PHASES: u8 = 4;

/// The animation phase at `now_millis`, `0..PHASES`.
pub fn phase(now_millis: u64) -> u8 {
    u8::try_from((now_millis / PHASE_MILLIS) % u64::from(PHASES)).unwrap_or(0)
}

/// Whether any entry animates — the event loop redraws on the phase clock
/// only while this is true.
pub fn animating(entries: &[Entry]) -> bool {
    entries.iter().any(|e| e.doing == Doing::Running)
}

/// Context-level live telemetry and posture shown on the separator strip
/// alongside unsettled tool calls.
#[derive(Debug, Clone, Default)]
pub struct StripHud<'a> {
    pub hud: Option<&'a kaijutsu_types::ContextHud>,
    pub kernel: Option<kaijutsu_types::KernelId>,
    pub performer: Option<&'a str>,
    /// Full slot route, with the model leaf retained for narrow terminals.
    pub route: Option<&'a str>,
    pub chat_model: Option<&'a str>,
    /// Streaming phase observed on the open block in `ContextMirror`
    /// (`"thinking"` or `"writing"`), ahead of the next `listContexts` poll.
    pub open_phase: Option<&'a str>,
    pub bg_running: u32,
    pub bg_oldest_age: Option<Duration>,
    pub bg_failed_code: Option<i32>,
    pub now_millis: u64,
}

/// The separator / in-flight row at `width`, with default (empty) [`StripHud`].
pub fn strip_line(
    entries: &[Entry],
    width: u16,
    palette: &Palette,
    phase: u8,
    streaming: bool,
) -> Line<'static> {
    strip_line_with_hud(entries, width, palette, phase, streaming, &StripHud::default())
}

/// The separator / in-flight row at `width`:
/// - Left side: `⛔ HELD` refusal chip, active gate judging chip, unsettled tool
///   chips (or live streaming/council phase + token rate + entropy sparkline),
///   and background shell job chips.
/// - Right side of the `─` rule: bump streak, residual control count, `--decide`
///   program, chat model name, active gate judge, and operational weather glyphs
///   + council timing when width allows. Always exactly `width` display cells.
pub fn strip_line_with_hud(
    entries: &[Entry],
    width: u16,
    palette: &Palette,
    phase: u8,
    streaming: bool,
    strip_hud: &StripHud<'_>,
) -> Line<'static> {
    use ratatui::style::Style;

    let width = usize::from(width.max(1));
    let hud = strip_hud.hud;
    let spinner = SPINNER[usize::from(phase % PHASES)];

    struct Chip {
        text: String,
        style: Style,
        lead_rule: bool,
    }

    let mut left: Vec<Chip> = Vec::new();
    if hud.is_some_and(|h| h.held_refusal) {
        left.push(Chip {
            text: " ⛔ HELD · refusal ".to_string(),
            style: palette.warning(),
            lead_rule: false,
        });
    }
    if let Some(h) = hud
        && let Some(tool) = h.judging_tool.as_deref()
    {
        let age_ms = strip_hud
            .now_millis
            .saturating_sub(h.judging_started_at.unwrap_or(strip_hud.now_millis));
        let age = crate::status::format_age(Duration::from_millis(age_ms));
        let gate = h.gate_label.as_deref().map(|g| format!(" ({g})")).unwrap_or_default();
        left.push(Chip {
            text: format!(" {spinner} {tool} · judging{gate} · {age} "),
            style: palette.strip_region(&Doing::Running, phase),
            lead_rule: false,
        });
    }
    for entry in entries {
        left.push(Chip {
            text: format!(" {} ", entry_text(entry, phase)),
            style: palette.strip_region(&entry.doing, phase),
            lead_rule: false,
        });
    }
    let has_judging = hud.is_some_and(|h| h.judging_tool.is_some());
    // A listing can observe an admitted turn from before this client subscribed.
    // No stream event means we cannot yet say which phase it is in.
    if entries.is_empty() && !has_judging && !streaming
        && strip_hud.kernel.is_some() && hud.is_some_and(|h| h.turn_in_flight)
    {
        left.push(Chip {
            text: " turn active ".into(),
            style: palette.status(),
            lead_rule: false,
        });
    }
    if entries.is_empty() && !has_judging && streaming {
        let is_council = hud.is_some_and(|h| h.is_council_backend);
        let text = if is_council {
            let word = strip_hud
                .open_phase
                .or_else(|| hud.and_then(|h| h.council_phase.as_deref()))
                .unwrap_or("streaming");
            let tps = hud
                .and_then(|h| h.council_tps)
                .map(|r| format!(" · {r:.1}t/s"))
                .unwrap_or_default();
            let ent = hud
                .and_then(|h| h.council_entropy.as_deref())
                .map(|e| format!(" · H {e}"))
                .unwrap_or_default();
            let ell = if tps.is_empty() && ent.is_empty() { "…" } else { "" };
            format!("{spinner} {word}{ell}{tps}{ent} ")
        } else {
            let word = if strip_hud.open_phase == Some("thinking") {
                "thinking…"
            } else {
                "streaming…"
            };
            format!("{spinner} {word} ")
        };
        left.push(Chip {
            text,
            style: palette.status(),
            lead_rule: left.is_empty(),
        });
    }
    if strip_hud.bg_running > 0 {
        let age = strip_hud
            .bg_oldest_age
            .map(|d| format!(" · {}", crate::status::format_age(d)))
            .unwrap_or_default();
        left.push(Chip {
            text: format!(" ⚙ {} bg{age} ", strip_hud.bg_running),
            style: palette.status(),
            lead_rule: false,
        });
    } else if let Some(code) = strip_hud.bg_failed_code {
        left.push(Chip {
            text: format!(" ✗ bg exit {code} "),
            style: palette.warning(),
            lead_rule: false,
        });
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for (i, chip) in left.iter().enumerate() {
        if chip.lead_rule {
            let full = format!("─ {}", chip.text);
            let full_w = display_width(&full);
            if full_w >= width {
                let clipped = clip_cols(&full, width);
                let w = display_width(&clipped);
                spans.push(Span::styled(clipped, chip.style));
                if w < width {
                    spans.push(Span::styled(" ".repeat(width - w), palette.divider()));
                }
                return Line::from(spans);
            }
            spans.push(Span::styled("─ ".to_string(), palette.divider()));
            spans.push(Span::styled(chip.text.clone(), chip.style));
            used += full_w;
            continue;
        }
        let sep = if i == 0 { 0 } else { 1 };
        let cell = display_width(&chip.text);
        if used + sep + cell > width {
            let left_cols = width.saturating_sub(used + sep);
            if left_cols > 1 {
                if sep == 1 {
                    spans.push(Span::styled(" ".to_string(), palette.divider()));
                    used += 1;
                }
                let clipped = clip_cols(&chip.text, left_cols - 1);
                let w = display_width(&clipped);
                spans.push(Span::styled(format!("{clipped}…"), chip.style));
                used += w + 1;
            } else if left_cols == 1 {
                if sep == 1 {
                    spans.push(Span::styled(" ".to_string(), palette.divider()));
                    used += 1;
                }
                spans.push(Span::styled("…".to_string(), chip.style));
                used += 1;
            }
            break;
        }
        if sep == 1 {
            spans.push(Span::styled(" ".to_string(), palette.divider()));
        }
        spans.push(Span::styled(chip.text.clone(), chip.style));
        used += sep + cell;
    }

    // Assemble right-side posture & council/weather badges, ordered by display
    // position `(order, priority, text, style)` so low-priority items drop first
    // on narrow terminals while survivors stay in reading order.
    let mut right_candidates: Vec<(u8, u8, String, Style)> = Vec::new();
    if let Some(kernel) = strip_hud.kernel {
        right_candidates.push((3, 7, kaijutsu_present::context::kernel_label(kernel), palette.divider()));
    }
    if let Some(name) = strip_hud.performer.filter(|s| !s.is_empty()) {
        right_candidates.push((4, 6, name.to_string(), palette.divider()));
    }
    // Candidates with the same position are alternatives, most specific first.
    for model in [strip_hud.route, strip_hud.chat_model].into_iter().flatten().filter(|m| !m.is_empty()) {
        right_candidates.push((5, 3, model.to_string(), palette.divider()));
    }
    if let Some(h) = hud {
        if h.bump_streak > 0 {
            let count = if h.bump_limit > 0 {
                format!("{}/{}", h.bump_streak, h.bump_limit)
            } else {
                h.bump_streak.to_string()
            };
            let flavor = h
                .last_bump_flavor
                .as_deref()
                .map(|f| format!(" ({f})"))
                .unwrap_or_default();
            right_candidates.push((0, 0, format!("bump {count}{flavor}"), palette.warning()));
        }
        if h.control_count > 0 {
            right_candidates.push((1, 2, format!("⌖ ctl×{}", h.control_count), palette.divider()));
        }
        if let Some(prog) = h.decide_program.as_deref() {
            right_candidates.push((2, 5, format!("decide:{prog}"), palette.divider()));
        }
        if h.judging_tool.is_none()
            && let Some(gate) = h.gate_label.as_deref()
        {
            right_candidates.push((6, 4, format!("⚖ {gate}"), palette.divider()));
        }
        let mut council_tail: Vec<String> = Vec::new();
        if let Some(vibe) = h.vibe.as_deref() {
            council_tail.push(vibe.to_string());
        }
        if h.is_council_backend && !streaming {
            if let Some(tps) = h.council_tps {
                council_tail.push(format!("{tps:.0}t/s"));
            }
            if let Some(ttft) = h.council_ttft_ms {
                if ttft >= 1000 {
                    council_tail.push(format!("ttft {:.1}s", ttft as f32 / 1000.0));
                } else {
                    council_tail.push(format!("ttft {ttft}ms"));
                }
            }
            if let Some(ent) = h.council_entropy.as_deref() {
                council_tail.push(format!("H {ent}"));
            }
        }
        if !council_tail.is_empty() {
            let joined = match (h.vibe.is_some(), council_tail.len()) {
                (true, n) if n > 1 => format!("{} {}", council_tail[0], council_tail[1..].join(" · ")),
                _ => council_tail.join(" · "),
            };
            right_candidates.push((7, 1, joined, palette.status()));
        }
    }

    if !right_candidates.is_empty() && used + 4 < width {
        right_candidates.sort_by_key(|c| c.1);
        let mut kept: Vec<(u8, String, Style)> = Vec::new();
        // Three columns per badge for the framing spaces and rule, or the separator.
        let mut rule_w = width - used;
        for (order, _, text, style) in right_candidates {
            let cost = display_width(&text) + 3;
            if cost + 2 <= rule_w && !kept.iter().any(|c| c.0 == order) {
                rule_w -= cost;
                kept.push((order, text, style));
            }
        }
        if !kept.is_empty() {
            kept.sort_by_key(|c| c.0);
            spans.push(Span::styled("─".repeat(rule_w), palette.divider()));
            spans.push(Span::styled(" ".to_string(), palette.divider()));
            for (idx, (_, text, style)) in kept.into_iter().enumerate() {
                if idx > 0 {
                    spans.push(Span::styled(" · ".to_string(), palette.divider()));
                }
                spans.push(Span::styled(text, style));
            }
            spans.push(Span::styled(" ─".to_string(), palette.divider()));
            return Line::from(spans);
        }
    }

    if used < width {
        spans.push(Span::styled("─".repeat(width - used), palette.divider()));
    }
    Line::from(spans)
}

/// The running spinner, one glyph per phase.
const SPINNER: [char; PHASES as usize] = ['◐', '◓', '◑', '◒'];

/// `◐ shell cargo test -p x · 4s` / `⏳ shell_write · waiting on ask 01a0686d · 17h`.
fn entry_text(entry: &Entry, phase: u8) -> String {
    let age = crate::status::format_age(entry.age);
    let head = if entry.arg.is_empty() {
        entry.tool.clone()
    } else {
        format!("{} {}", entry.tool, entry.arg)
    };
    match &entry.doing {
        Doing::Running => format!("{} {head} · {age}", SPINNER[usize::from(phase % PHASES)]),
        Doing::Waiting { ask: Some(ask) } => format!("⏳ {head} · waiting on ask {} · {age}", short_ask(ask)),
        Doing::Waiting { ask: None } => format!("⏳ {head} · waiting · {age}"),
    }
}

/// `tool_name` when the block carries one, else the kind's own word.
fn tool_label(block: &BlockSnapshot) -> String {
    match block.tool_name.as_deref() {
        Some(name) if !name.is_empty() => name.rsplit('.').next().unwrap_or(name).to_string(),
        _ => match block.kind {
            BlockKind::ToolCall => "call".to_string(),
            _ => "result".to_string(),
        },
    }
}

/// The first `MAX_ARG` characters of the call's argument on one line: a
/// shell command as typed when the input is `{"command": …}`, else the
/// raw input with its whitespace folded.
const MAX_ARG: usize = 32;
fn short_arg(input: &str) -> String {
    let text = serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|v| {
            ["command", "path", "pattern", "query"]
                .iter()
                .find_map(|k| v.get(k).and_then(|x| x.as_str()).map(str::to_string))
        })
        .unwrap_or_else(|| input.to_string());
    let folded: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() > MAX_ARG {
        folded.chars().take(MAX_ARG - 1).collect::<String>() + "…"
    } else {
        folded
    }
}

/// The first segment of a uuid, the same eight characters `kj ledger list`
/// keys on.
fn short_ask(ask: &str) -> &str {
    ask.split('-').next().unwrap_or(ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;
    use kaijutsu_types::{BlockSnapshotBuilder, ContextId, PrincipalId, Role};

    use std::collections::BTreeMap;

    type NoAsks = BTreeMap<BlockId, String>;

    fn call(ctx: ContextId, seq: u64, status: Status, tool: &str, input: &str, at: u64) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(ctx, PrincipalId::new(), seq), BlockKind::ToolCall)
            .role(Role::Model)
            .status(status)
            .tool_name(tool)
            .tool_input(input)
            .content(input)
            .created_at(at)
            .build()
    }

    fn result(ctx: ContextId, seq: u64, status: Status, call: BlockId, text: &str, at: u64) -> BlockSnapshot {
        BlockSnapshotBuilder::new(BlockId::new(ctx, PrincipalId::new(), seq), BlockKind::ToolResult)
            .role(Role::Tool)
            .status(status)
            .tool_call_id(call)
            .content(text)
            .created_at(at)
            .build()
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_running_call_is_one_entry_with_its_command_and_age() {
        let ctx = ContextId::new();
        let c = call(ctx, 1, Status::Running, "builtin.shell.shell", r#"{"command":"cargo test -p kaijutsu-kernel"}"#, 10_000);
        let entries = entries([&c].into_iter(), 14_000, &NoAsks::new());
        assert_eq!(
            entries,
            vec![Entry {
                tool: "shell".to_string(),
                arg: "cargo test -p kaijutsu-kernel".to_string(),
                doing: Doing::Running,
                age: Duration::from_secs(4),
            }]
        );
        assert_eq!(
            text(&strip_line(&entries, 80, &Palette::builtin(), 0, false)).trim_end_matches('─'),
            " ◐ shell cargo test -p kaijutsu-kernel · 4s "
        );

        // When a background summarizer lands a gloss on `block.summary`, the
        // strip smooshes to it while ignoring pure gate verdict stamps.
        let mut smooshed = c.clone();
        smooshed.summary = Some("run kernel unit tests · jev-1.13 🌊 ✓ .97".into());
        assert_eq!(super::entries([&smooshed].into_iter(), 14_000, &NoAsks::new())[0].arg, "run kernel unit tests");
        let mut gate_only = c.clone();
        gate_only.summary = Some("jev-1.13 🌊 ✓ .97".into());
        assert_eq!(super::entries([&gate_only].into_iter(), 14_000, &NoAsks::new())[0].arg, "cargo test -p kaijutsu-kernel");
    }

    #[test]
    fn active_route_waits_for_a_gate_even_before_the_result_arrives() {
        let ctx = ContextId::new();
        let call = call(ctx, 1, Status::Waiting, "shell", "{}", 0);
        let held = entries([&call].into_iter(), 0, &NoAsks::new());
        assert_eq!(held[0].doing, Doing::Waiting { ask: None });
        let asks = BTreeMap::from([(call.id, "01a0686d-895e".to_string())]);
        let held = entries([&call].into_iter(), 0, &asks);
        assert_eq!(held[0].doing, Doing::Waiting { ask: Some("01a0686d-895e".to_string()) });
        assert!(!animating(&held));
    }

    #[test]
    fn active_route_pending_result_alone_is_not_a_verified_wait() {
        let ctx = ContextId::new();
        let call = call(ctx, 1, Status::Running, "shell", "{}", 0);
        let pending = result(ctx, 2, Status::Pending, call.id, "", 0);
        let strip = entries([&call, &pending].into_iter(), 0, &NoAsks::new());
        assert_eq!(strip[0].doing, Doing::Running);
    }

    /// A gate's result refines its call's entry: `waiting on ask <id>`,
    /// not a second entry. The ask comes from the ledger's join on the
    /// call's block id, never from the result's text.
    #[test]
    fn a_waiting_result_names_its_ask_by_the_calls_block_id() {
        let ctx = ContextId::new();
        let c = call(ctx, 7, Status::Waiting, "shell_write", r#"{"command":"cargo test"}"#, 0);
        let r = result(ctx, 8, Status::Waiting, c.id, "gate for risk-advisory is waiting on a human — nothing was run.", 0);
        let asks = BTreeMap::from([(c.id, "01a0686d-895e-7b31-aa17-e497ed849f67".to_string())]);
        let entries = entries([&c, &r].into_iter(), 3_600_000, &asks);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].doing, Doing::Waiting { ask: Some("01a0686d-895e-7b31-aa17-e497ed849f67".to_string()) });
        let line = text(&strip_line(&entries, 80, &Palette::builtin(), 2, false));
        assert!(line.contains("⏳ shell_write cargo test · waiting on ask 01a0686d · 1h00m"), "{line:?}");
        assert!(!animating(&entries), "a held ask has nothing to animate");
    }

    /// Text that merely says `ask <uuid>` names nothing: a decoy in the
    /// result is ignored, and a result whose call has no ask waits unnamed.
    #[test]
    fn gate_text_naming_an_ask_is_ignored() {
        let ctx = ContextId::new();
        // A decoy minted first sorts first (principal ids are time-ordered):
        // a first-value lookup would take it.
        let other = BlockId::new(ctx, PrincipalId::new(), 0);
        std::thread::sleep(Duration::from_millis(3));
        let c = call(ctx, 7, Status::Waiting, "shell_write", r#"{"command":"cargo test"}"#, 0);
        assert!(other < c.id);
        let decoy = "waiting on a human: ask 99999999-aaaa-bbbb-cccc-dddddddddddd (pending)";
        let r = result(ctx, 8, Status::Waiting, c.id, decoy, 0);
        let unnamed = entries([&c, &r].into_iter(), 0, &NoAsks::new());
        assert_eq!(unnamed[0].doing, Doing::Waiting { ask: None }, "the text is not the join");
        let asks = BTreeMap::from([
            (c.id, "01a0686d-895e-7b31-aa17-e497ed849f67".to_string()),
            (other, "deadbeef-0000".to_string()),
        ]);
        let named = entries([&c, &r].into_iter(), 0, &asks);
        assert_eq!(named[0].doing, Doing::Waiting { ask: Some("01a0686d-895e-7b31-aa17-e497ed849f67".to_string()) });
    }

    /// A held result whose call is not in the strip is an entry of its
    /// own; its `tool_call_id` still joins the ask.
    #[test]
    fn an_orphan_held_result_joins_its_ask_through_its_call_id() {
        let ctx = ContextId::new();
        let gone = BlockId::new(ctx, PrincipalId::new(), 3);
        let r = result(ctx, 8, Status::Waiting, gone, "gate …", 0);
        let asks = BTreeMap::from([(gone, "01a0686d-895e".to_string())]);
        let entries = entries([&r].into_iter(), 0, &asks);
        assert_eq!(entries[0].doing, Doing::Waiting { ask: Some("01a0686d-895e".to_string()) });
    }

    /// The index keys open asks by the call that raised them; an ask no
    /// call raised is absent, and the older of two asks on one call wins.
    #[test]
    fn the_ask_index_joins_calls_to_their_oldest_open_ask() {
        let ctx = ContextId::new();
        let call_id = BlockId::new(ctx, PrincipalId::new(), 1);
        let mut old = crate::asks::fixtures::summary("old-1", ctx, "rm");
        old.tool_call_block_id = Some(call_id);
        old.created_at_ms = 1;
        let mut new = crate::asks::fixtures::summary("new-2", ctx, "rm");
        new.tool_call_block_id = Some(call_id);
        new.created_at_ms = 2;
        let none = crate::asks::fixtures::summary("none-3", ctx, "rm");
        let open: BTreeMap<String, AskSummary> =
            [old, new, none].into_iter().map(|ask| (ask.request_id.clone(), ask)).collect();
        assert_eq!(ask_index(&open), BTreeMap::from([(call_id, "old-1".to_string())]));
    }

    /// Each held call gets its own ask, not the first one in the index.
    #[test]
    fn each_held_call_joins_its_own_ask() {
        let ctx = ContextId::new();
        let a = call(ctx, 1, Status::Waiting, "shell_write", "{}", 0);
        let b = call(ctx, 2, Status::Waiting, "shell_write", "{}", 0);
        let ra = result(ctx, 3, Status::Waiting, a.id, "gate", 0);
        let rb = result(ctx, 4, Status::Waiting, b.id, "gate", 0);
        let asks = BTreeMap::from([(a.id, "aaaa-1".to_string()), (b.id, "bbbb-2".to_string())]);
        let got = entries([&a, &b, &ra, &rb].into_iter(), 0, &asks);
        let named: Vec<_> = got.iter().map(|e| e.doing.clone()).collect();
        assert_eq!(
            named,
            vec![Doing::Waiting { ask: Some("aaaa-1".into()) }, Doing::Waiting { ask: Some("bbbb-2".into()) }]
        );
    }

    /// A `Running` result is the tool's output streaming in; it stays in
    /// the stream, and a settled pair is nobody's business here.
    #[test]
    fn only_calls_and_held_results_leave_the_stream() {
        let ctx = ContextId::new();
        let c = call(ctx, 1, Status::Running, "shell", "{}", 0);
        assert!(takes_from_stream(&c));
        assert!(takes_from_stream(&result(ctx, 2, Status::Waiting, c.id, "gate …", 0)));
        assert!(!takes_from_stream(&result(ctx, 2, Status::Running, c.id, "test foo ... ok", 0)));
        assert!(!takes_from_stream(&call(ctx, 3, Status::Done, "shell", "{}", 0)));
        assert!(!takes_from_stream(&result(ctx, 4, Status::Done, c.id, "ok", 0)));
    }

    /// Two regions share the row; the row is always exactly `width` wide
    /// (the ground pads it), and an overflowing entry is clipped with `…`
    /// rather than wrapping the strip to two rows.
    #[test]
    fn the_strip_is_one_row_at_any_width() {
        let ctx = ContextId::new();
        let a = call(ctx, 1, Status::Running, "shell", r#"{"command":"cargo build"}"#, 0);
        let b = call(ctx, 2, Status::Running, "grep", r#"{"pattern":"fn main"}"#, 0);
        let entries = entries([&a, &b].into_iter(), 1000, &NoAsks::new());
        assert_eq!(entries.len(), 2);
        for width in [12u16, 30, 80] {
            let line = strip_line(&entries, width, &Palette::builtin(), 0, false);
            assert_eq!(text(&line).chars().count(), usize::from(width), "width {width}");
        }
        let wide = text(&strip_line(&entries, 80, &Palette::builtin(), 0, false));
        assert!(wide.contains("◐ shell cargo build · 1s") && wide.contains("◐ grep fn main · 1s"), "{wide:?}");
        let empty = text(&strip_line(&[], 20, &Palette::builtin(), 0, false));
        assert_eq!(empty, "─".repeat(20));
        let streaming = text(&strip_line(&[], 30, &Palette::builtin(), 0, true));
        assert!(streaming.contains("◐ streaming…"), "{streaming:?}");
        assert_eq!(streaming.chars().count(), 30);
    }

    /// A running entry turns its spinner and breathes its ground with the
    /// phase; the phase comes from the clock, one step per `PHASE_MILLIS`.
    #[test]
    fn a_running_entry_animates_with_the_phase() {
        let ctx = ContextId::new();
        let c = call(ctx, 1, Status::Running, "shell", "{}", 0);
        let entries = entries([&c].into_iter(), 1000, &NoAsks::new());
        assert!(animating(&entries));
        let frames: Vec<Line<'static>> = (0..PHASES).map(|p| strip_line(&entries, 40, &Palette::builtin(), p, false)).collect();
        let glyphs: Vec<char> = frames.iter().map(|l| text(l).trim_start().chars().next().unwrap()).collect();
        assert_eq!(glyphs, SPINNER.to_vec());
        let grounds: Vec<_> = frames.iter().map(|l| l.spans[0].style.bg).collect();
        assert!(grounds.iter().any(|g| *g != grounds[0]), "the ground breathes: {grounds:?}");
        assert_eq!(phase(0), 0);
        assert_eq!(phase(PHASE_MILLIS), 1);
        assert_eq!(phase(PHASE_MILLIS * u64::from(PHASES)), 0);
    }

    #[test]
    fn strip_line_unicode_width_accuracy() {
        let ctx = ContextId::new();
        let c = call(ctx, 1, Status::Waiting, "shell", r#"{"command":"cargo test"}"#, 0);
        let r = result(ctx, 2, Status::Waiting, c.id, "gate", 0);
        let asks = BTreeMap::from([(c.id, "01a0686d-895e-7b31-aa17-e497ed849f67".to_string())]);
        let waiting = entries([&c, &r].into_iter(), 1000, &asks);
        for width in [24u16, 80] {
            let line = strip_line(&waiting, width, &Palette::builtin(), 0, false);
            let rendered = text(&line);
            assert_eq!(UnicodeWidthStr::width(rendered.as_str()), usize::from(width), "width {width}");
        }

        let c_emoji = call(ctx, 3, Status::Running, "shell", r#"{"command":"🌊🔍 cargo test"}"#, 0);
        let entries_emoji = entries([&c_emoji].into_iter(), 1000, &NoAsks::new());
        for width in [20u16, 80] {
            let line = strip_line(&entries_emoji, width, &Palette::builtin(), 0, false);
            let rendered = text(&line);
            assert_eq!(UnicodeWidthStr::width(rendered.as_str()), usize::from(width), "emoji width {width}");
        }
    }

    #[test]
    fn strip_hud_renders_refusal_judging_background_posture_and_council_vibe() {
        let hud = kaijutsu_types::ContextHud {
            is_council_backend: true,
            held_refusal: true,
            control_count: 2,
            decide_program: Some("haiku".into()),
            gate_label: Some("jev-1.13".into()),
            bump_streak: 1,
            bump_limit: 3,
            last_bump_flavor: Some("network".into()),
            judging_tool: None,
            judging_started_at: None,
            vibe: Some("🌊🔍".into()),
            council_phase: None,
            council_tps: Some(58.4),
            council_ttft_ms: Some(140),
            council_entropy: Some("▂▃▅▂".into()),
            ..Default::default()
        };
        let strip_hud = StripHud {
            hud: Some(&hud),
            chat_model: Some("gemini-4-neon"),
            open_phase: None,
            bg_running: 1,
            bg_oldest_age: Some(Duration::from_secs(12)),
            bg_failed_code: None,
            now_millis: 50_000,
            ..Default::default()
        };
        let wide = text(&strip_line_with_hud(&[], 150, &Palette::builtin(), 0, false, &strip_hud));
        assert_eq!(UnicodeWidthStr::width(wide.as_str()), 150);
        assert!(wide.contains("⛔ HELD · refusal"), "{wide:?}");
        assert!(wide.contains("⚙ 1 bg · 12s"), "{wide:?}");
        assert!(wide.contains("bump 1/3 (network)"), "{wide:?}");
        assert!(wide.contains("⌖ ctl×2"), "{wide:?}");
        assert!(wide.contains("decide:haiku · gemini-4-neon · ⚖ jev-1.13 · 🌊🔍 58t/s · ttft 140ms · H ▂▃▅▂"), "{wide:?}");

        // Chat model renders on the right even without a gate judge or council HUD.
        let model_only = StripHud {
            chat_model: Some("gemini-4-neon"),
            ..Default::default()
        };
        let idle = text(&strip_line_with_hud(&[], 60, &Palette::builtin(), 0, false, &model_only));
        assert_eq!(UnicodeWidthStr::width(idle.as_str()), 60);
        assert!(idle.ends_with(" gemini-4-neon ─"), "{idle:?}");

        // Narrow widths drop lower-priority right items while keeping exact column count.
        for width in [16u16, 42, 68, 96] {
            let line = strip_line_with_hud(&[], width, &Palette::builtin(), 1, false, &strip_hud);
            let rendered = text(&line);
            assert_eq!(UnicodeWidthStr::width(rendered.as_str()), usize::from(width), "width {width}: {rendered:?}");
        }

        // Council streaming renders live phase, token rate, and entropy sparkline on the left.
        let streaming_hud = StripHud {
            hud: Some(&kaijutsu_types::ContextHud {
                is_council_backend: true,
                vibe: Some("🌊".into()),
                council_tps: Some(61.2),
                council_entropy: Some("▁▂▃▂".into()),
                ..Default::default()
            }),
            open_phase: Some("thinking"),
            ..Default::default()
        };
        let stream_line = text(&strip_line_with_hud(&[], 90, &Palette::builtin(), 1, true, &streaming_hud));
        assert_eq!(UnicodeWidthStr::width(stream_line.as_str()), 90);
        assert!(stream_line.contains("◓ thinking · 61.2t/s · H ▁▂▃▂"), "{stream_line:?}");
        assert!(stream_line.contains("🌊"), "{stream_line:?}");

        // Active gate model call renders animated judging chip on the left.
        let judging_hud = StripHud {
            hud: Some(&kaijutsu_types::ContextHud {
                gate_label: Some("jev-1.13".into()),
                judging_tool: Some("shell_write".into()),
                judging_started_at: Some(1_000),
                ..Default::default()
            }),
            now_millis: 3_000,
            ..Default::default()
        };
        let judging_line = text(&strip_line_with_hud(&[], 80, &Palette::builtin(), 0, true, &judging_hud));
        assert_eq!(UnicodeWidthStr::width(judging_line.as_str()), 80);
        assert!(judging_line.contains("◐ shell_write · judging (jev-1.13) · 2s"), "{judging_line:?}");
    }
}
