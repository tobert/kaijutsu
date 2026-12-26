//! Kaish syntax validation, command planning projections, and Tier-0 glosses.
//!
//! Parses and plans kaish commands in-process with `kaish-kernel` — the same
//! grammar the kernel executes, with zero subprocess I/O — so clients and the
//! kernel summarizer share one deterministic structural baseline.

use kaish_kernel::parser;
use kaish_types::plan::PlannedCommand;
use serde_json::{Value, json};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Result of validating a kaish command.
#[derive(Debug, Clone)]
pub struct ValidationResult {
    /// Whether the input is syntactically valid.
    pub valid: bool,
    /// Error messages if invalid (used for future error position highlighting).
    pub errors: Vec<SyntaxError>,
    /// Whether input is incomplete (could be valid with more input).
    pub incomplete: bool,
}

/// A syntax error with location information.
#[derive(Debug, Clone)]
pub struct SyntaxError {
    /// Byte offset of the start of the error.
    pub start: usize,
    /// Byte offset of the end of the error.
    pub end: usize,
    /// Human-readable error message.
    pub message: String,
}

/// Validate a kaish command string.
pub fn validate(input: &str) -> ValidationResult {
    if input.trim().is_empty() {
        return ValidationResult {
            valid: true,
            errors: Vec::new(),
            incomplete: false,
        };
    }

    match parser::parse(input) {
        Ok(_ast) => ValidationResult {
            valid: true,
            errors: Vec::new(),
            incomplete: false,
        },
        Err(errs) => {
            let mut errors = Vec::new();
            let mut incomplete = false;

            for err in errs {
                let msg = err.message.clone();
                if msg.contains("end of input") || msg.contains("unexpected end") {
                    incomplete = true;
                }
                errors.push(SyntaxError {
                    start: err.span.start,
                    end: err.span.end,
                    message: msg,
                });
            }

            ValidationResult {
                valid: false,
                errors,
                incomplete,
            }
        }
    }
}

/// Display-column width of `s`.
fn cols(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Clip `s` to `max_cols` display columns with a trailing `…` when truncated.
pub fn ellipsize_cols(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if cols(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Middle-shorten a path to `max_cols` display columns, collapsing any `home`
/// prefix to `~` and preserving the leading anchor (`~/` or `/`) plus trailing
/// path segments (`~/…/crates/kaijutsu-tui`).
pub fn compact_path(path: &str, home: Option<&str>, max_cols: usize) -> String {
    let normalized = match home.filter(|h| !h.is_empty()) {
        Some(h) if path == h => "~".to_string(),
        Some(h) => match path.strip_prefix(h) {
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => path.to_string(),
        },
        None => path.to_string(),
    };
    if cols(&normalized) <= max_cols {
        return normalized;
    }
    let (prefix, rest) = if let Some(r) = normalized.strip_prefix("~/") {
        ("~/", r)
    } else if let Some(r) = normalized.strip_prefix('/') {
        ("/", r)
    } else {
        ("", normalized.as_str())
    };
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        for keep in (1..parts.len()).rev() {
            let tail = parts[parts.len() - keep..].join("/");
            let candidate = if prefix.is_empty() {
                format!("…/{tail}")
            } else {
                format!("{prefix}…/{tail}")
            };
            if cols(&candidate) <= max_cols {
                return candidate;
            }
        }
    }
    ellipsize_cols(&normalized, max_cols)
}

fn command_leaf(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.contains('/') && !trimmed.starts_with("./") {
        trimmed.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(trimmed)
    } else {
        trimmed
    }
}

/// Extract deterministic command leaf names in execution order from one or
/// more kaish statements (`["git", "rm"]`, `["cargo"]`). Consecutive
/// duplicates collapse to one entry.
pub fn planned_verbs(program: &str) -> Vec<String> {
    fn push_verb(verbs: &mut Vec<String>, raw: &str) {
        let leaf = command_leaf(raw);
        if !leaf.is_empty() && verbs.last().map(String::as_str) != Some(leaf) {
            verbs.push(leaf.to_string());
        }
    }

    let mut verbs: Vec<String> = Vec::new();
    if let Ok(statements) = kaish_kernel::plan_program(program) {
        for stmt in &statements {
            for cmd in &stmt.plan.commands {
                push_verb(&mut verbs, &cmd.name);
            }
        }
    }
    if verbs.is_empty()
        && let Some(first) = program.split_whitespace().next()
    {
        push_verb(&mut verbs, first);
    }
    verbs
}

/// Project `program` via `kaish_kernel::plan_program` into a compact,
/// heredoc-safe JSON summary (~30–60 tokens) suitable for a small fast model.
pub fn compact_plan_json(program: &str) -> Option<Value> {
    let statements = kaish_kernel::plan_program(program).ok()?;
    if statements.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(statements.len().min(8));
    for stmt in statements.iter().take(8) {
        let mut cmds = Vec::with_capacity(stmt.plan.commands.len().min(8));
        for cmd in stmt.plan.commands.iter().take(8) {
            cmds.push(compact_cmd_json(cmd));
        }
        out.push(json!({ "cmds": cmds }));
    }
    if statements.len() > 8 {
        out.push(json!({ "more_statements": statements.len() - 8 }));
    }
    Some(Value::Array(out))
}

fn compact_cmd_json(cmd: &PlannedCommand) -> Value {
    let args: Vec<String> = cmd
        .args
        .iter()
        .take(10)
        .map(|a| {
            let s = a.literal_value().map(str::to_string).unwrap_or_else(|| a.display());
            let folded: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
            ellipsize_cols(&folded, 64)
        })
        .collect();
    let redirs: Vec<String> = cmd
        .redirects
        .iter()
        .take(4)
        .map(|r| {
            if r.kind == "<<" || r.kind == "<<-" {
                format!("{} <heredoc>", r.kind)
            } else {
                let target = r
                    .target
                    .literal_value()
                    .map(str::to_string)
                    .unwrap_or_else(|| r.target.display());
                format!("{} {}", r.kind, ellipsize_cols(&target, 48))
            }
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("cmd".into(), Value::String(command_leaf(&cmd.name).to_string()));
    if !args.is_empty() {
        obj.insert("args".into(), json!(args));
    }
    if !cmd.heredocs.is_empty() {
        let bytes: usize = cmd
            .heredocs
            .iter()
            .map(|h| h.body.literal_value().map_or_else(|| h.body.display().len(), str::len))
            .sum();
        obj.insert("heredoc_bytes".into(), json!(bytes));
    }
    if !redirs.is_empty() {
        obj.insert("redirects".into(), json!(redirs));
    }
    Value::Object(obj)
}

/// Result of Tier-0 structural tool/command glossing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGloss {
    /// Immediate display string clipped to the requested column budget.
    pub text: String,
    /// True when the command is complex/dense enough to benefit from an async
    /// Tier-1 model summarizer pass (`&&` chains, scripts, heredocs, >40 cols).
    pub needs_model: bool,
}

/// Produce an instant Tier-0 display gloss for a tool call, and decide whether
/// it warrants an async Tier-1 fast-model smoosh pass.
pub fn tier0_tool_gloss(
    tool_name: Option<&str>,
    tool_input: Option<&str>,
    max_cols: usize,
) -> ToolGloss {
    let raw = tool_input.unwrap_or("");
    let parsed = serde_json::from_str::<Value>(raw).ok();
    let is_shell = tool_name
        .map(|n| n.rsplit('.').next().unwrap_or(n))
        .is_some_and(|leaf| leaf.starts_with("shell") || leaf == "bash" || leaf == "kaish");

    if is_shell
        && let Some(command) = parsed
            .as_ref()
            .and_then(|v| v.get("command").and_then(Value::as_str))
    {
        return tier0_shell_command_gloss(command, max_cols);
    }

    let extracted = parsed
        .as_ref()
        .and_then(|v| {
            ["command", "path", "pattern", "query", "url", "label"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_str).map(str::to_string))
        })
        .unwrap_or_else(|| raw.to_string());
    let folded: String = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
    let shortened = if folded.starts_with('/') || folded.starts_with("~/") {
        compact_path(&folded, None, max_cols)
    } else {
        ellipsize_cols(&folded, max_cols)
    };
    let needs_model = cols(&folded) > 48;
    ToolGloss { text: shortened, needs_model }
}

/// Tier-0 gloss specifically for a shell command string.
pub fn tier0_shell_command_gloss(command: &str, max_cols: usize) -> ToolGloss {
    let folded: String = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let Ok(statements) = kaish_kernel::plan_program(command) else {
        return ToolGloss {
            text: ellipsize_cols(&folded, max_cols),
            needs_model: cols(&folded) > 36,
        };
    };
    if statements.is_empty() {
        return ToolGloss { text: String::new(), needs_model: false };
    }

    let total_cmds: usize = statements.iter().map(|s| s.plan.commands.len()).sum();
    let has_heredoc = statements
        .iter()
        .flat_map(|s| s.plan.commands.iter())
        .any(|c| !c.heredocs.is_empty() || c.redirects.iter().any(|r| r.kind.starts_with("<<")));
    let has_inline_script = statements
        .iter()
        .flat_map(|s| s.plan.commands.iter())
        .any(is_inline_script_command);
    let has_multiline = command.trim().contains('\n');

    // Simple single command (or 2-stage read filter like `rg foo | head -n 20`)
    // without heredocs or `-c` scripts: shorten path args and check width.
    let simple_two_stage = statements.len() == 1
        && total_cmds == 2
        && matches!(
            command_leaf(&statements[0].plan.commands[1].name),
            "head" | "tail" | "wc" | "grep" | "rg" | "sort" | "uniq"
        );

    if !has_heredoc && !has_inline_script && !has_multiline && (total_cmds == 1 || simple_two_stage) {
        let rendered = if cols(&folded) <= max_cols.min(40) {
            folded.clone()
        } else {
            render_compact_command_chain(&statements, max_cols)
        };
        let needs_model = cols(&folded) > 40;
        return ToolGloss {
            text: ellipsize_cols(&rendered, max_cols),
            needs_model,
        };
    }

    // Multi-statement or complex command: build a deterministic structural preview
    // (`git worktree remove … && rm -rf …`) and flag `needs_model = true`.
    let preview = render_compact_command_chain(&statements, max_cols);
    ToolGloss {
        text: ellipsize_cols(&preview, max_cols),
        needs_model: true,
    }
}

fn is_inline_script_command(cmd: &PlannedCommand) -> bool {
    let leaf = command_leaf(&cmd.name);
    let script_host = matches!(
        leaf,
        "python" | "python3" | "bash" | "sh" | "zsh" | "node" | "ruby" | "perl" | "jq" | "awk" | "sed"
    );
    script_host
        && cmd.args.iter().any(|a| {
            a.literal_value()
                .is_some_and(|w| w == "-c" || w == "-e" || w.len() > 36)
        })
}

fn render_compact_command_chain(
    statements: &[kaish_kernel::PlannedStatement],
    max_cols: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for stmt in statements.iter().take(4) {
        let mut stage_parts: Vec<String> = Vec::new();
        for cmd in stmt.plan.commands.iter().take(3) {
            let leaf = command_leaf(&cmd.name);
            let mut tokens = vec![leaf.to_string()];
            for arg in cmd.args.iter().take(3) {
                let raw = arg.literal_value().map(str::to_string).unwrap_or_else(|| arg.display());
                let folded: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                let piece = if folded.contains('/') && cols(&folded) > 18 {
                    compact_path(&folded, None, 18)
                } else {
                    ellipsize_cols(&folded, 18)
                };
                tokens.push(piece);
            }
            if cmd.args.len() > 3 {
                tokens.push("…".to_string());
            }
            stage_parts.push(tokens.join(" "));
        }
        if !stage_parts.is_empty() {
            parts.push(stage_parts.join(" | "));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    ellipsize_cols(&parts.join(" · "), max_cols)
}

/// Whether `s` is a settled gate verdict stamp (`council::gate::hud_stamp`).
pub fn is_gate_stamp(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && (trimmed.contains(" ✓")
            || trimmed.contains(" ↻ bump")
            || trimmed.contains(" ⛔ report")
            || trimmed.ends_with(" · miss")
            || trimmed.contains(" → ask"))
}

/// Split a `ToolCall` block's `summary` field into `(command_gloss, gate_stamp)`.
///
/// Both ride `BlockSnapshot.summary` separated by `" · "` so settled tool
/// dividers render `gloss · gate_stamp · HH:MM:SS` while the in-flight strip,
/// picker, and ledger can read the command gloss on its own.
pub fn split_tool_summary(summary: Option<&str>) -> (Option<&str>, Option<&str>) {
    let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    if let Some((left, right)) = s.rsplit_once(" · ")
        && is_gate_stamp(right)
        && !is_gate_stamp(left)
    {
        // Note: `Outcome::Miss` formats as `{judge} · miss`, where `right` is `"miss"`,
        // not a full gate stamp, so `is_gate_stamp(right)` is false and we handle
        // ` · miss` next.
        return (Some(left.trim()).filter(|l| !l.is_empty()), Some(right.trim()));
    }
    if let Some(before_miss) = s.strip_suffix(" · miss")
        && let Some((left, judge)) = before_miss.rsplit_once(" · ")
    {
        let gate_start = s.len() - (judge.len() + " · miss".len());
        return (
            Some(left.trim()).filter(|l| !l.is_empty()),
            Some(s[gate_start..].trim()),
        );
    }
    if is_gate_stamp(s) {
        (None, Some(s))
    } else {
        (Some(s), None)
    }
}

/// Race-free join of an optional `ToolCall` command gloss and gate verdict stamp.
pub fn merge_tool_summary(gloss: Option<&str>, gate_stamp: Option<&str>) -> Option<String> {
    let clean_gloss = gloss
        .map(|g| g.replace(" · ", ", "))
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let clean_gate = gate_stamp.map(str::trim).filter(|g| !g.is_empty());
    match (clean_gloss, clean_gate) {
        (Some(g), Some(stamp)) => Some(format!("{g} · {stamp}")),
        (Some(g), None) => Some(g),
        (None, Some(stamp)) => Some(stamp.to_string()),
        (None, None) => None,
    }
}

/// Extract a clean one-line session-intent preview from a `Role::User` prompt
/// or drive brief (skipping XML envelope tags and markdown code fences).
pub fn tier0_prompt_gloss(text: &str, max_cols: usize) -> Option<String> {
    let mut in_fence = false;
    let mut chosen = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        // Skip standalone XML wrapper tags (`<arrival>`, `</drift>`, etc.).
        if line.starts_with('<') && line.ends_with('>') && !line[1..line.len() - 1].contains(' ') {
            continue;
        }
        let cleaned = line
            .trim_start_matches(['#', '>', '-', '*', ' '])
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        chosen = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        break;
    }
    if chosen.is_empty() {
        return None;
    }
    // Prefer stopping cleanly at the first sentence boundary when it already
    // carries enough signal (>= 18 chars) and overflows `max_cols`.
    if cols(&chosen) > max_cols
        && let Some(idx) = chosen.find(". ").or_else(|| chosen.find("? ")).or_else(|| chosen.find("; "))
        && idx >= 18
    {
        chosen.truncate(idx);
    }
    Some(ellipsize_cols(&chosen, max_cols))
}

/// Parsed guardian/judge summary extracted from an ask's notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardianBadge {
    pub judge: String,
    pub verdict: String,
    /// Whole-percent probabilities (`0..=100`) when from a Decisions judge.
    pub p_allow: Option<u8>,
    pub p_ask: Option<u8>,
    pub p_report: Option<u8>,
    pub rationale: Option<String>,
}

impl GuardianBadge {
    /// Compact one-line summary: `⚖ luna · ask 57% (allow 41%, report 2%) — rationale`.
    pub fn compact_line(&self) -> String {
        let scores = match (self.p_allow, self.p_ask, self.p_report) {
            (Some(allow), Some(ask), Some(rep)) => match self.verdict.as_str() {
                "allow" => format!("allow {allow}% (ask {ask}%, report {rep}%)"),
                "report" => format!("report {rep}% (ask {ask}%, allow {allow}%)"),
                _ => format!("ask {ask}% (allow {allow}%, report {rep}%)"),
            },
            _ => self.verdict.clone(),
        };
        match self.rationale.as_deref().filter(|r| !r.is_empty()) {
            Some(why) => format!("⚖ {} · {scores} — {why}", self.judge),
            None => format!("⚖ {} · {scores}", self.judge),
        }
    }
}

/// Parse any guardian/decisions paragraph out of `notes`, returning the structured
/// [`GuardianBadge`] plus the remaining notes untouched.
pub fn parse_guardian_notes(notes: &[&str]) -> (Option<GuardianBadge>, Vec<String>) {
    let mut badge: Option<GuardianBadge> = None;
    let mut rest = Vec::new();
    for &note in notes {
        let (first, more) = note.split_once('\n').unwrap_or((note, ""));
        if badge.is_none()
            && let Some(parsed) = try_parse_guardian_line(first)
        {
            badge = Some(parsed);
            if !more.trim().is_empty() {
                rest.push(more.to_string());
            }
        } else {
            rest.push(note.to_string());
        }
    }
    (badge, rest)
}

fn try_parse_guardian_line(note: &str) -> Option<GuardianBadge> {
    // Matches e.g.:
    // `decisions judge (openrouter/jev) answered ask: p(allow) 0.412, p(ask) 0.571, p(report) 0.017; allowing requires...`
    // `decisions judge (openrouter/jev): p(allow) 0.120, p(ask) 0.850, p(report) 0.030`
    // `decisions judge: p(allow) 0.9`
    // `guardian (luna-guardian) answered deny: medium risk — writes outside cwd`
    let trimmed = note.trim();
    let (kind_word, judge_raw, rest) = if let Some(open) = trimmed.find('(')
        && trimmed[..open]
            .trim()
            .pipe_is_judge_noun()
    {
        let kind = trimmed[..open].trim();
        let after_open = &trimmed[open + 1..];
        let close = after_open.find(')')?;
        let inside = after_open[..close].trim();
        let after_close = after_open[close + 1..].trim();
        (kind, inside, after_close)
    } else if let Some((kind, after_colon)) = trimmed.split_once(':')
        && kind.trim().pipe_is_judge_noun()
    {
        (kind.trim(), kind.trim(), after_colon.trim())
    } else {
        return None;
    };

    let judge_leaf = judge_raw.rsplit('/').next().unwrap_or(judge_raw).trim();
    let judge = if judge_leaf.is_empty() {
        kind_word.to_string()
    } else {
        judge_leaf.to_string()
    };

    let (explicit_verdict, detail_raw) = if let Some(answered) = rest.strip_prefix("answered ") {
        let (v, d) = answered.split_once(':')?;
        (Some(v.trim().to_string()), d.trim())
    } else if let Some(stripped) = rest.strip_prefix(':') {
        (None, stripped.trim())
    } else if !trimmed[..trimmed.find(':').unwrap_or(0)].contains('(') {
        (None, rest)
    } else {
        return None;
    };

    // Strip trailing retry timing suffix like `(2 attempts in 140 ms)`.
    let detail = if let Some(idx) = detail_raw.rfind(" (")
        && detail_raw.ends_with(" ms)")
        && detail_raw[idx..].contains("attempt")
    {
        detail_raw[..idx].trim()
    } else {
        detail_raw
    };

    let parse_pct = |key: &str| -> Option<u8> {
        let idx = detail.find(key)?;
        let tail = detail[idx + key.len()..].trim_start();
        let num_str: String = tail
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let val: f64 = num_str.parse().ok()?;
        Some((val * 100.0).round().clamp(0.0, 100.0) as u8)
    };

    let p_allow = parse_pct("p(allow)");
    let p_ask = parse_pct("p(ask)");
    let p_report = parse_pct("p(report)");
    if explicit_verdict.is_none() && p_allow.is_none() && p_ask.is_none() && p_report.is_none() {
        return None;
    }

    let verdict = explicit_verdict.unwrap_or_else(|| {
        let a = p_allow.unwrap_or(0);
        let k = p_ask.unwrap_or(0);
        let r = p_report.unwrap_or(0);
        if r > a && r >= k {
            "report".to_string()
        } else if a >= k {
            "allow".to_string()
        } else {
            "ask".to_string()
        }
    });

    let rationale = if p_allow.is_some() {
        // Strip boilerplate `; allowing requires a choice of allow...`
        detail.split_once(';').and_then(|(_, after)| {
            let r = after.trim();
            (!r.is_empty() && !r.starts_with("allowing requires")).then(|| r.to_string())
        })
    } else {
        (!detail.is_empty()).then(|| detail.to_string())
    };

    Some(GuardianBadge {
        judge,
        verdict,
        p_allow,
        p_ask,
        p_report,
        rationale,
    })
}

trait JudgeNounExt {
    fn pipe_is_judge_noun(&self) -> bool;
}

impl JudgeNounExt for str {
    fn pipe_is_judge_noun(&self) -> bool {
        matches!(self, "decisions judge" | "judge" | "guardian" | "council")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_simple_command() {
        let result = validate("echo hello");
        assert!(result.valid);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn test_validate_pipe() {
        let result = validate("ls | grep foo");
        assert!(result.valid);
    }

    #[test]
    fn test_validate_empty() {
        let result = validate("");
        assert!(result.valid);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn planned_verbs_extracts_ordered_command_leaves() {
        assert_eq!(
            planned_verbs("git worktree remove --force /work/wt/old && /usr/bin/rm -rf /work/wt/old"),
            vec!["git", "rm"]
        );
        assert_eq!(
            planned_verbs("cargo test -p kaijutsu-tui && cargo test -p kaijutsu-kernel"),
            vec!["cargo"]
        );
    }

    #[test]
    fn compact_plan_json_collapses_large_heredocs() {
        let big = "line of python\n".repeat(200);
        let cmd = format!("cat <<'EOF' > /tmp/gen.py\n{big}EOF\npython3 /tmp/gen.py --check");
        let plan = compact_plan_json(&cmd).expect("valid plan");
        let serialized = plan.to_string();
        assert!(serialized.len() < 300, "heredoc body must be collapsed: {serialized}");
        assert!(serialized.contains("heredoc_bytes"), "{serialized}");
        assert!(serialized.contains("python3"), "{serialized}");
    }

    #[test]
    fn tier0_tool_gloss_shortcuts_short_commands_and_flags_complex_ones() {
        let short = tier0_tool_gloss(
            Some("builtin.shell.shell"),
            Some(r#"{"command":"cargo test -p kaijutsu-kernel"}"#),
            32,
        );
        assert_eq!(short.text, "cargo test -p kaijutsu-kernel");
        assert!(!short.needs_model, "short single command needs no LLM call");

        let complex = tier0_tool_gloss(
            Some("shell_write"),
            Some(r#"{"command":"git worktree remove --force /work/wt/old-ui && rm -rf /work/wt/old-ui-scratch"}"#),
            44,
        );
        assert!(complex.needs_model, "multi-statement command asks for Tier-1 smoosh");
        assert!(complex.text.contains("git"), "{complex:?}");
    }

    #[test]
    fn split_and_merge_tool_summary_commute_across_gate_stamps() {
        assert_eq!(
            split_tool_summary(Some("jev-1.13 🌊 ✓ .97")),
            (None, Some("jev-1.13 🌊 ✓ .97"))
        );
        assert_eq!(
            split_tool_summary(Some("remove old worktree")),
            (Some("remove old worktree"), None)
        );
        let merged = merge_tool_summary(Some("remove old worktree"), Some("jev-1.13 🌊 ✓ .97"));
        assert_eq!(merged.as_deref(), Some("remove old worktree · jev-1.13 🌊 ✓ .97"));
        assert_eq!(
            split_tool_summary(merged.as_deref()),
            (Some("remove old worktree"), Some("jev-1.13 🌊 ✓ .97"))
        );

        let miss = merge_tool_summary(Some("fetch local metrics"), Some("luna · miss"));
        assert_eq!(
            split_tool_summary(miss.as_deref()),
            (Some("fetch local metrics"), Some("luna · miss"))
        );
    }

    #[test]
    fn tier0_prompt_gloss_skips_xml_wrappers_and_fences() {
        let prompt = "<arrival>\n\nI want to rethink the tui's status bar, the bottom row, and maybe the 3rd row too. Take a look at what it does now.";
        let gloss = tier0_prompt_gloss(prompt, 56).unwrap();
        assert!(gloss.starts_with("I want to rethink the tui's status bar"), "{gloss:?}");
        assert!(cols(&gloss) <= 56);
    }

    /// The reason a judge gave is the one line; what follows it in the same
    /// note stays a note.
    #[test]
    fn parse_guardian_notes_gives_a_judges_reason_on_one_line() {
        let notes = ["decisions judge (jev/typesafe/jev-1.13) answered bump: This would destroy work that exists nowhere else.\nThe judge refused this before, saying: This would destroy work."];
        let (badge, rest) = parse_guardian_notes(&notes);
        assert_eq!(
            badge.expect("a badge").compact_line(),
            "⚖ jev-1.13 · bump — This would destroy work that exists nowhere else."
        );
        assert_eq!(rest, ["The judge refused this before, saying: This would destroy work."]);
    }

    #[test]
    fn parse_guardian_notes_extracts_probabilities_and_rationale() {
        let notes = [
            "judge (decisions) answered ask: p(allow) 0.412, p(ask) 0.571, p(report) 0.017; allowing requires a choice of allow and p(allow) >= 0.9",
            "Deletes /work/wt/old outside context cwd.",
        ];
        let (badge, rest) = parse_guardian_notes(&notes);
        let badge = badge.expect("parsed guardian badge");
        assert_eq!(badge.judge, "decisions");
        assert_eq!(badge.p_ask, Some(57));
        assert_eq!(badge.p_allow, Some(41));
        assert_eq!(badge.p_report, Some(2));
        assert_eq!(badge.compact_line(), "⚖ decisions · ask 57% (allow 41%, report 2%)");
        assert_eq!(rest, vec!["Deletes /work/wt/old outside context cwd."]);

        let real_decisions = [
            "decisions judge (openrouter/jev) answered ask: p(allow) 0.120, p(ask) 0.850, p(report) 0.030; allowing requires a choice of allow and p(allow) >= 0.9 (2 attempts in 140 ms)",
        ];
        let (b2, rest2) = parse_guardian_notes(&real_decisions);
        let b2 = b2.expect("parsed decisions judge note");
        assert_eq!(b2.judge, "jev");
        assert_eq!(b2.compact_line(), "⚖ jev · ask 85% (allow 12%, report 3%)");
        assert!(rest2.is_empty());
    }
}
