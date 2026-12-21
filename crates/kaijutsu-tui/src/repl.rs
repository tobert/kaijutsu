//! Kernel-hosted kaish REPL surface for `kaijutsu-tui` (`Ctrl+Z`).
//!
//! Swaps the conversation transcript and compose box for the active context's
//! persistent kernel kaish REPL while keeping the bottom status bar and
//! `Ctrl+A` seat chords live. Pure state + rendering + key handling; RPC calls
//! live in `run/`.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use kaijutsu_client::{ReplEntry, ReplExecReply, ReplJobInfo, ReplJobKind, ReplSnapshot};
use kaijutsu_present::format::BlockTone;
use kaijutsu_types::ContextId;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use crate::present::Palette;
use crate::width::{display_width, ellipsize};

/// Maximum entries retained client-side (matches kernel cap).
const MAX_ENTRIES: usize = 200;
/// Maximum history lines retained client-side (matches kernel cap).
const MAX_HISTORY: usize = 500;

/// Vi mode of the REPL prompt. Always starts in [`ReplViMode::Insert`] so
/// `Ctrl+Z`, type command, `Enter` works immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplViMode {
    #[default]
    Insert,
    Normal,
}

impl ReplViMode {
    pub fn status_label(self) -> &'static str {
        match self {
            ReplViMode::Insert => "-- INSERT --",
            ReplViMode::Normal => "-- NORMAL --",
        }
    }
}

/// What a keystroke in the REPL asks the event loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplKeyOutcome {
    /// Handled locally (edit, scroll, mode switch, history).
    Handled,
    /// Execute this kaish statement on the kernel REPL.
    Execute(String),
    /// Interrupt the currently running kernel REPL command (`Ctrl+C`).
    Interrupt,
    /// Return to the conversation (`fg` / `Ctrl+D`).
    ResumeClient,
    /// Suspend the TUI process to the parent host shell (`SIGTSTP`).
    HostSuspend,
    /// Post a status-line notice.
    Notice(String),
}

/// Live client state of an attached kernel REPL session.
#[derive(Debug, Clone)]
pub struct ReplState {
    pub repl_id: u64,
    pub context_id: ContextId,
    pub cwd: String,
    pub last_exit_code: i32,
    pub entries: Vec<ReplEntry>,
    pub jobs: Vec<ReplJobInfo>,
    pub history: Vec<String>,
    history_cursor: Option<usize>,
    history_stash: String,
    /// Current prompt text.
    pub input: String,
    /// Cursor position as a char index in `input`.
    pub cursor: usize,
    pub mode: ReplViMode,
    /// Currently executing command (in flight on the kernel).
    pub running: Option<String>,
    /// Lines scrolled up from the bottom of the REPL transcript (`0` = tail).
    pub scroll: usize,
    /// Entry IDs explicitly folded out of the way by `Ctrl+O` (expanded by default).
    folded: HashSet<u64>,
    /// True after warning once on `Ctrl+D` while kaish bg jobs are still running.
    eof_warned: bool,
    /// Banner shown when the REPL is freshly entered.
    pub client_label: String,
    /// Pending `d`/`c`/`y` operator in Normal mode.
    pending_op: Option<char>,
}

impl ReplState {
    pub fn from_snapshot(snap: ReplSnapshot, client_label: String) -> Self {
        Self {
            repl_id: snap.repl_id,
            context_id: snap.context_id,
            cwd: snap.cwd,
            last_exit_code: snap.last_exit_code,
            entries: snap.entries,
            jobs: snap.jobs,
            history: snap.history,
            history_cursor: None,
            history_stash: String::new(),
            input: String::new(),
            cursor: 0,
            mode: ReplViMode::Insert,
            running: None,
            scroll: 0,
            folded: HashSet::new(),
            eof_warned: false,
            client_label,
            pending_op: None,
        }
    }

    /// Apply a completed execution reply from the kernel.
    pub fn apply_exec(&mut self, reply: ReplExecReply) {
        self.running = None;
        self.cwd = reply.cwd;
        self.jobs = reply.jobs;
        self.last_exit_code = reply.entry.exit_code;
        if !reply.resume_client {
            if !self.entries.iter().any(|e| e.id == reply.entry.id) {
                self.entries.push(reply.entry);
                if self.entries.len() > MAX_ENTRIES {
                    let excess = self.entries.len() - MAX_ENTRIES;
                    self.entries.drain(..excess);
                }
            }
            self.scroll = 0;
        }
        self.eof_warned = false;
    }

    /// Insert pasted text at the cursor (normalized to `\n` line endings).
    pub fn paste(&mut self, text: &str) {
        if self.running.is_some() {
            return;
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let byte = self.char_to_byte(self.cursor);
        self.input.insert_str(byte, &normalized);
        self.cursor += normalized.chars().count();
        self.mode = ReplViMode::Insert;
        self.history_cursor = None;
    }

    /// Number of logical rows the current prompt occupies.
    pub fn prompt_rows(&self) -> usize {
        if self.running.is_some() {
            1
        } else {
            self.input.split('\n').count().max(1)
        }
    }

    /// Apply a reset snapshot from the kernel.
    pub fn apply_reset(&mut self, snap: ReplSnapshot) {
        self.repl_id = snap.repl_id;
        self.context_id = snap.context_id;
        self.cwd = snap.cwd;
        self.last_exit_code = snap.last_exit_code;
        self.entries = snap.entries;
        self.jobs = snap.jobs;
        self.history = snap.history;
        self.running = None;
        self.scroll = 0;
        self.folded.clear();
        self.eof_warned = false;
    }

    /// Number of currently running kaish background jobs.
    pub fn running_bg_jobs(&self) -> usize {
        self.jobs
            .iter()
            .filter(|j| j.kind == ReplJobKind::Kaish && j.status == "Running")
            .count()
    }

    /// Shorten `cwd` for the status bar (collapse `$HOME` prefix to `~`).
    pub fn short_cwd(&self) -> String {
        static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let home = HOME.get_or_init(|| {
            dirs::home_dir().and_then(|p| p.into_os_string().into_string().ok())
        });
        if let Some(home) = home.as_deref()
            && let Some(rest) = self.cwd.strip_prefix(home)
        {
            return if rest.is_empty() {
                "~".to_string()
            } else {
                format!("~{rest}")
            };
        }
        self.cwd.clone()
    }

    /// Toggle fold on the most recent entry with output (expanded by default,
    /// `Ctrl+O` folds it out of the way). Returns `true` if toggled.
    pub fn toggle_latest_fold(&mut self) -> bool {
        let Some(entry) = self.entries.iter().rev().find(|e| has_output(e)) else {
            return false;
        };
        let id = entry.id;
        if !self.folded.remove(&id) {
            self.folded.insert(id);
        }
        true
    }

    /// Handle one terminal key event while the REPL is active.
    pub fn handle_key(&mut self, key: KeyEvent) -> ReplKeyOutcome {
        if key.kind == KeyEventKind::Release {
            return ReplKeyOutcome::Handled;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Global REPL shortcuts (active in both Insert and Normal mode).
        match key.code {
            KeyCode::Char('c') if ctrl => {
                self.pending_op = None;
                self.eof_warned = false;
                if self.running.is_some() {
                    return ReplKeyOutcome::Interrupt;
                }
                self.input.clear();
                self.cursor = 0;
                self.history_cursor = None;
                return ReplKeyOutcome::Handled;
            }
            KeyCode::Char('z') if ctrl => {
                return ReplKeyOutcome::HostSuspend;
            }
            KeyCode::Char('o') if ctrl => {
                if self.toggle_latest_fold() {
                    return ReplKeyOutcome::Handled;
                }
                return ReplKeyOutcome::Notice("nothing to fold in REPL output".into());
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                return ReplKeyOutcome::Handled;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                return ReplKeyOutcome::Handled;
            }
            _ => {}
        }

        // While a command is running, ignore editing keys except scrolling and Ctrl+C/Ctrl+Z above.
        if self.running.is_some() {
            return ReplKeyOutcome::Handled;
        }

        match self.mode {
            ReplViMode::Insert => self.handle_insert_key(key, ctrl, shift),
            ReplViMode::Normal => self.handle_normal_key(key, ctrl),
        }
    }

    fn handle_insert_key(&mut self, key: KeyEvent, ctrl: bool, shift: bool) -> ReplKeyOutcome {
        if key.code != KeyCode::Char('d') || !ctrl {
            self.eof_warned = false;
        }
        match key.code {
            KeyCode::Esc => {
                self.mode = ReplViMode::Normal;
                let len = self.char_len();
                if self.cursor >= len && len > 0 {
                    self.cursor = len - 1;
                }
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('d') if ctrl => {
                if self.input.is_empty() {
                    let bg = self.running_bg_jobs();
                    if bg > 0 && !self.eof_warned {
                        self.eof_warned = true;
                        return ReplKeyOutcome::Notice(format!(
                            "{bg} background job(s) running — press Ctrl+D again or `fg tui` to return"
                        ));
                    }
                    return ReplKeyOutcome::ResumeClient;
                }
                self.delete_char_at_cursor();
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('u') if ctrl => {
                let byte = self.char_to_byte(self.cursor);
                self.input.drain(..byte);
                self.cursor = 0;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('k') if ctrl => {
                let byte = self.char_to_byte(self.cursor);
                self.input.truncate(byte);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.char_len();
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_prev_word();
                ReplKeyOutcome::Handled
            }
            KeyCode::Enter => {
                if shift || self.input.ends_with('\\') {
                    self.insert_char('\n');
                    return ReplKeyOutcome::Handled;
                }
                self.submit()
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.delete_char_at_cursor();
                }
                ReplKeyOutcome::Handled
            }
            KeyCode::Delete => {
                self.delete_char_at_cursor();
                ReplKeyOutcome::Handled
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                ReplKeyOutcome::Handled
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.char_len());
                ReplKeyOutcome::Handled
            }
            KeyCode::Home => {
                self.cursor = 0;
                ReplKeyOutcome::Handled
            }
            KeyCode::End => {
                self.cursor = self.char_len();
                ReplKeyOutcome::Handled
            }
            KeyCode::Up => {
                self.history_prev();
                ReplKeyOutcome::Handled
            }
            KeyCode::Down => {
                self.history_next();
                ReplKeyOutcome::Handled
            }
            KeyCode::Char(c) if !ctrl => {
                self.insert_char(c);
                ReplKeyOutcome::Handled
            }
            _ => ReplKeyOutcome::Handled,
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent, ctrl: bool) -> ReplKeyOutcome {
        if let Some(op) = self.pending_op.take() {
            match (op, key.code) {
                ('d', KeyCode::Char('d')) => {
                    self.input.clear();
                    self.cursor = 0;
                    return ReplKeyOutcome::Handled;
                }
                ('c', KeyCode::Char('c')) => {
                    self.input.clear();
                    self.cursor = 0;
                    self.mode = ReplViMode::Insert;
                    return ReplKeyOutcome::Handled;
                }
                _ => return ReplKeyOutcome::Handled,
            }
        }

        match key.code {
            KeyCode::Char('i') if !ctrl => {
                self.mode = ReplViMode::Insert;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('a') if !ctrl => {
                self.cursor = (self.cursor + 1).min(self.char_len());
                self.mode = ReplViMode::Insert;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('I') if !ctrl => {
                self.cursor = 0;
                self.mode = ReplViMode::Insert;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('A') if !ctrl => {
                self.cursor = self.char_len();
                self.mode = ReplViMode::Insert;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('h') | KeyCode::Left if !ctrl => {
                self.cursor = self.cursor.saturating_sub(1);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('l') | KeyCode::Right if !ctrl => {
                let max = self.char_len().saturating_sub(1);
                self.cursor = (self.cursor + 1).min(max);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('0') | KeyCode::Home if !ctrl => {
                self.cursor = 0;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('$') | KeyCode::End if !ctrl => {
                self.cursor = self.char_len().saturating_sub(1);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('w') if !ctrl => {
                self.cursor = next_word_start(&self.input, self.cursor);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('b') if !ctrl => {
                self.cursor = prev_word_start(&self.input, self.cursor);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('x') if !ctrl => {
                self.delete_char_at_cursor();
                let len = self.char_len();
                if self.cursor >= len && len > 0 {
                    self.cursor = len - 1;
                }
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('D') if !ctrl => {
                let byte = self.char_to_byte(self.cursor);
                self.input.truncate(byte);
                let len = self.char_len();
                if self.cursor >= len && len > 0 {
                    self.cursor = len - 1;
                }
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('C') if !ctrl => {
                let byte = self.char_to_byte(self.cursor);
                self.input.truncate(byte);
                self.mode = ReplViMode::Insert;
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('d') if !ctrl => {
                self.pending_op = Some('d');
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('c') if !ctrl => {
                self.pending_op = Some('c');
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                self.history_prev();
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                self.history_next();
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('u') if ctrl => {
                self.scroll = self.scroll.saturating_add(10);
                ReplKeyOutcome::Handled
            }
            KeyCode::Char('d') if ctrl => {
                self.scroll = self.scroll.saturating_sub(10);
                ReplKeyOutcome::Handled
            }
            KeyCode::Enter => self.submit(),
            _ => ReplKeyOutcome::Handled,
        }
    }

    fn submit(&mut self) -> ReplKeyOutcome {
        let code = self.input.clone();
        self.input.clear();
        self.cursor = 0;
        self.history_cursor = None;
        self.history_stash.clear();
        self.mode = ReplViMode::Insert;
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return ReplKeyOutcome::Handled;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            if self.history.len() > MAX_HISTORY {
                let excess = self.history.len() - MAX_HISTORY;
                self.history.drain(..excess);
            }
        }
        self.running = Some(code.clone());
        self.scroll = 0;
        ReplKeyOutcome::Execute(code)
    }

    fn char_len(&self) -> usize {
        self.input.chars().count()
    }

    fn char_to_byte(&self, idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(idx)
            .map_or(self.input.len(), |(b, _)| b)
    }

    fn insert_char(&mut self, c: char) {
        let byte = self.char_to_byte(self.cursor);
        self.input.insert(byte, c);
        self.cursor += 1;
        self.history_cursor = None;
    }

    fn delete_char_at_cursor(&mut self) {
        let byte = self.char_to_byte(self.cursor);
        if byte < self.input.len() {
            let ch_len = self.input[byte..].chars().next().map_or(0, char::len_utf8);
            self.input.drain(byte..byte + ch_len);
        }
    }

    fn delete_prev_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let target = prev_word_start(&self.input, self.cursor);
        let start = self.char_to_byte(target);
        let end = self.char_to_byte(self.cursor);
        self.input.drain(start..end);
        self.cursor = target;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.history_stash = self.input.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next_idx);
        self.input = self.history[next_idx].clone();
        self.cursor = self.char_len();
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_cursor = None;
            self.input = std::mem::take(&mut self.history_stash);
        } else {
            let next = idx + 1;
            self.history_cursor = Some(next);
            self.input = self.history[next].clone();
        }
        self.cursor = self.char_len();
    }

    /// Render the REPL transcript window (flush-left entries, folded long outputs,
    /// running spinner, and initial stopped-job banner).
    pub fn render_transcript(
        &self,
        width: u16,
        height: u16,
        now_millis: u64,
        palette: &Palette,
    ) -> Vec<Line<'static>> {
        if height == 0 {
            return Vec::new();
        }
        let w = usize::from(width.max(1));
        let mut all: Vec<Line<'static>> = Vec::new();

        // Show the stopped-client job banner with live `+` marker matching `jobs`.
        let client_is_current = self
            .jobs
            .iter()
            .find(|j| j.kind == ReplJobKind::Client)
            .is_none_or(|j| j.current);
        let marker = if client_is_current { '+' } else { ' ' };
        all.push(Line::from(vec![
            Span::styled(format!("[0]{marker}  Stopped   "), palette.status_warning()),
            Span::styled(self.client_label.clone(), palette.status()),
        ]));

        let body_width = w.saturating_sub(2).max(1);
        for entry in &self.entries {
            all.push(Line::default());
            all.push(entry_header_line(entry, w, palette));

            let out_lines: Vec<&str> = if entry.stdout.is_empty() {
                Vec::new()
            } else {
                entry.stdout.lines().collect()
            };
            let err_lines: Vec<&str> = if entry.stderr.is_empty() {
                Vec::new()
            } else {
                entry.stderr.lines().collect()
            };
            let total_body = out_lines.len() + err_lines.len();
            let folded = total_body > 0 && self.folded.contains(&entry.id);
            if folded {
                all.push(Line::styled(
                    format!("  ▸ {total_body} lines  (Ctrl+O to expand)"),
                    palette.block(BlockTone::Thinking),
                ));
            } else {
                for line in out_lines {
                    for chunk in wrap_str(line, body_width) {
                        all.push(Line::styled(format!("  {chunk}"), palette.block(BlockTone::ToolResult)));
                    }
                }
                for line in err_lines {
                    for chunk in wrap_str(line, body_width) {
                        all.push(Line::styled(format!("  {chunk}"), palette.block(BlockTone::ToolError)));
                    }
                }
            }
        }

        if let Some(ref cmd) = self.running {
            all.push(Line::default());
            let phase = usize::from(crate::inflight::phase(now_millis)) % 4;
            let spinner = ["◐", "◓", "◑", "◒"][phase];
            let left = format!("❯ {}", cmd.replace('\n', " ↵ "));
            let right = format!("{spinner} running");
            let gap = w.saturating_sub(display_width(&left) + display_width(&right)).max(1);
            all.push(Line::from(vec![
                Span::styled(left, palette.block(BlockTone::User)),
                Span::raw(" ".repeat(gap)),
                Span::styled(right, palette.warning()),
            ]));
        }

        let h = usize::from(height);
        let max_scroll = all.len().saturating_sub(h);
        let scroll = self.scroll.min(max_scroll);
        let end = all.len().saturating_sub(scroll);
        let start = end.saturating_sub(h);
        all[start..end].to_vec()
    }

    /// Render the prompt line(s) and return `(lines, cursor_position)` where
    /// `cursor_position` is `(row_within_prompt, col)`.
    pub fn render_prompt(&self, width: u16, palette: &Palette) -> (Vec<Line<'static>>, (u16, u16)) {
        let prefix = "❯ ";
        let cont_prefix = "· ";
        let prefix_w = display_width(prefix);
        if self.running.is_some() {
            let line = Line::from(vec![
                Span::styled(prefix.to_string(), palette.block(BlockTone::User)),
                Span::styled("(running — Ctrl+C to interrupt)".to_string(), palette.block(BlockTone::Thinking)),
            ]);
            return (vec![line], (0, prefix_w as u16));
        }

        let style = palette.compose().add_modifier(Modifier::BOLD);
        let raw_lines: Vec<&str> = self.input.split('\n').collect();
        let mut lines = Vec::with_capacity(raw_lines.len());
        for (i, text) in raw_lines.iter().enumerate() {
            let pfx = if i == 0 { prefix } else { cont_prefix };
            lines.push(Line::from(vec![
                Span::styled(pfx.to_string(), palette.block(BlockTone::User)),
                Span::styled((*text).to_string(), style),
            ]));
        }

        // Locate `(cursor_row, cursor_col)` across logical `\n`-delimited lines.
        let mut row = 0usize;
        let mut col_chars = 0usize;
        for (idx, ch) in self.input.chars().enumerate() {
            if idx == self.cursor {
                break;
            }
            if ch == '\n' {
                row += 1;
                col_chars = 0;
            } else {
                col_chars += 1;
            }
        }
        let line_text = raw_lines.get(row).copied().unwrap_or("");
        let before: String = line_text.chars().take(col_chars).collect();
        let col = (prefix_w + display_width(&before)).min(usize::from(width.saturating_sub(1)));
        (lines, (row as u16, col as u16))
    }

/// Render the REPL separator strip above the prompt (`─── kaish · <cwd> · <N jobs> ───`).
    pub fn render_separator(&self, width: u16, palette: &Palette) -> Line<'static> {
        let w = usize::from(width.max(1));
        if w < 10 {
            return Line::styled("─".repeat(w), palette.divider());
        }
        let cwd_cap = (w / 2).clamp(12, 40);
        let short = self.short_cwd();
        let cwd = compact_path(&short, cwd_cap);
        let bg = self.running_bg_jobs();

        let mut spans: Vec<Span<'static>> = Vec::new();
        let lead = if w >= 20 { "─── " } else { "─ " };
        spans.push(Span::styled(lead.to_string(), palette.divider()));
        let mut used = display_width(lead);

        let head = if cwd.is_empty() {
            "kaish".to_string()
        } else {
            format!("kaish · {cwd}")
        };
        let room_for_tail = if bg > 0 { 12 } else { 2 };
        let head_clipped = ellipsize(&head, w.saturating_sub(used + room_for_tail).max(1));
        used += display_width(&head_clipped);
        spans.push(Span::styled(head_clipped, palette.divider()));

        if bg > 0 {
            let word = if bg == 1 { "job" } else { "jobs" };
            let jobs_text = format!("{bg} {word}");
            let jobs_cost = 3 + display_width(&jobs_text);
            if used + jobs_cost + 2 <= w {
                spans.push(Span::styled(" · ".to_string(), palette.divider()));
                spans.push(Span::styled(jobs_text, palette.warning()));
                used += jobs_cost;
            }
        }

        if used < w {
            let pad = if used + 2 <= w {
                format!(" {}", "─".repeat(w - used - 1))
            } else {
                "─".repeat(w - used)
            };
            spans.push(Span::styled(pad, palette.divider()));
        }
        Line::from(spans)
    }
}

fn has_output(entry: &ReplEntry) -> bool {
    !entry.stdout.is_empty() || !entry.stderr.is_empty()
}

/// Shorten a path from the middle when wider than `max_cols`, keeping a leading
/// `~/` or `/` anchor and the trailing leaf components (`~/…/crates/kaijutsu-tui`).
fn compact_path(path: &str, max_cols: usize) -> String {
    if display_width(path) <= max_cols {
        return path.to_string();
    }
    let (prefix, rest) = if let Some(r) = path.strip_prefix("~/") {
        ("~/", r)
    } else if let Some(r) = path.strip_prefix('/') {
        ("/", r)
    } else {
        ("", path)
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
            if display_width(&candidate) <= max_cols {
                return candidate;
            }
        }
    }
    ellipsize(path, max_cols)
}

/// Hard-wrap a single line to at most `max_cols` display columns.
fn wrap_str(s: &str, max_cols: usize) -> Vec<String> {
    if s.is_empty() || display_width(s) <= max_cols {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in s.chars() {
        let ch_w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w + ch_w > max_cols && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += ch_w;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn entry_header_line(entry: &ReplEntry, width: usize, palette: &Palette) -> Line<'static> {
    let badge = if entry.exit_code == 0 {
        format!("✓ {}ms", entry.elapsed_ms)
    } else {
        format!("✗ {} · {}ms", entry.exit_code, entry.elapsed_ms)
    };
    let badge_w = display_width(&badge);
    let max_cmd = width.saturating_sub(badge_w + 3).max(4);
    let cmd_text = ellipsize(&format!("❯ {}", entry.command.replace('\n', " ↵ ")), max_cmd);
    let cmd_w = display_width(&cmd_text);
    let gap = width.saturating_sub(cmd_w + badge_w).max(1);
    let badge_style = if entry.exit_code == 0 {
        palette.status_active()
    } else {
        palette.alarm()
    };
    Line::from(vec![
        Span::styled(cmd_text, palette.block(BlockTone::User)),
        Span::raw(" ".repeat(gap)),
        Span::styled(badge, badge_style),
    ])
}

fn next_word_start(s: &str, cursor: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    if cursor >= len {
        return len.saturating_sub(1);
    }
    let mut i = cursor;
    while i < len && !chars[i].is_whitespace() {
        i += 1;
    }
    while i < len && chars[i].is_whitespace() {
        i += 1;
    }
    i.min(len.saturating_sub(1))
}

fn prev_word_start(s: &str, cursor: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    if cursor == 0 || chars.is_empty() {
        return 0;
    }
    let mut i = cursor.min(chars.len()).saturating_sub(1);
    while i > 0 && chars[i].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> ReplSnapshot {
        ReplSnapshot {
            repl_id: 1,
            context_id: ContextId::new(),
            cwd: "/tmp/work".into(),
            last_exit_code: 0,
            entries: Vec::new(),
            history: vec!["echo first".into(), "echo second".into()],
            jobs: vec![ReplJobInfo {
                id: 0,
                kind: ReplJobKind::Client,
                status: "Stopped".into(),
                command: "kaijutsu-tui (coder-1)".into(),
                current: true,
            }],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn repl_starts_in_insert_mode_and_submits_on_enter() {
        let mut repl = ReplState::from_snapshot(snap(), "kaijutsu-tui (coder-1)".into());
        assert_eq!(repl.mode, ReplViMode::Insert);
        for c in "ls -la".chars() {
            assert_eq!(repl.handle_key(key(KeyCode::Char(c))), ReplKeyOutcome::Handled);
        }
        assert_eq!(repl.input, "ls -la");
        assert_eq!(
            repl.handle_key(key(KeyCode::Enter)),
            ReplKeyOutcome::Execute("ls -la".into())
        );
        assert!(repl.input.is_empty());
        assert_eq!(repl.running.as_deref(), Some("ls -la"));
    }

    #[test]
    fn esc_enters_normal_mode_and_vi_motions_work() {
        let mut repl = ReplState::from_snapshot(snap(), "kaijutsu-tui (coder-1)".into());
        for c in "echo hello".chars() {
            repl.handle_key(key(KeyCode::Char(c)));
        }
        repl.handle_key(key(KeyCode::Esc));
        assert_eq!(repl.mode, ReplViMode::Normal);
        repl.handle_key(key(KeyCode::Char('0')));
        assert_eq!(repl.cursor, 0);
        repl.handle_key(key(KeyCode::Char('w')));
        assert_eq!(repl.cursor, 5);
        repl.handle_key(key(KeyCode::Char('D')));
        assert_eq!(repl.input, "echo ");
    }

    #[test]
    fn ctrl_d_resumes_client_or_warns_once_with_running_bg_jobs() {
        let mut repl = ReplState::from_snapshot(snap(), "kaijutsu-tui (coder-1)".into());
        assert_eq!(repl.handle_key(ctrl('d')), ReplKeyOutcome::ResumeClient);

        repl.jobs.push(ReplJobInfo {
            id: 1,
            kind: ReplJobKind::Kaish,
            status: "Running".into(),
            command: "sleep 30".into(),
            current: true,
        });
        assert!(matches!(repl.handle_key(ctrl('d')), ReplKeyOutcome::Notice(_)));
        assert_eq!(repl.handle_key(ctrl('d')), ReplKeyOutcome::ResumeClient);
    }

    #[test]
    fn history_navigation_walks_and_restores_stash() {
        let mut repl = ReplState::from_snapshot(snap(), "kaijutsu-tui (coder-1)".into());
        repl.handle_key(key(KeyCode::Char('x')));
        repl.handle_key(key(KeyCode::Up));
        assert_eq!(repl.input, "echo second");
        repl.handle_key(key(KeyCode::Up));
        assert_eq!(repl.input, "echo first");
        repl.handle_key(key(KeyCode::Down));
        assert_eq!(repl.input, "echo second");
        repl.handle_key(key(KeyCode::Down));
        assert_eq!(repl.input, "x");
    }

    #[test]
    fn ctrl_o_folds_and_reexpands_output_on_demand() {
        let mut repl = ReplState::from_snapshot(snap(), "kaijutsu-tui (coder-1)".into());
        let big = (1..=20).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        repl.entries.push(ReplEntry {
            id: 1,
            command: "seq 1 20".into(),
            stdout: big,
            stderr: String::new(),
            exit_code: 0,
            elapsed_ms: 4,
            data_json: None,
        });
        let palette = Palette::default();
        // Expanded by default so output is immediately visible.
        let initial = repl.render_transcript(80, 30, 0, &palette);
        assert!(initial.iter().any(|l| l.to_string().contains("line 20")));

        // Ctrl+O folds it out of the way.
        assert_eq!(repl.handle_key(ctrl('o')), ReplKeyOutcome::Handled);
        let folded = repl.render_transcript(80, 30, 0, &palette);
        assert!(folded.iter().any(|l| l.to_string().contains("Ctrl+O to expand")));

        // Second Ctrl+O expands it back.
        assert_eq!(repl.handle_key(ctrl('o')), ReplKeyOutcome::Handled);
        let expanded = repl.render_transcript(80, 30, 0, &palette);
        assert!(expanded.iter().any(|l| l.to_string().contains("line 20")));
    }

    #[test]
    fn repl_separator_renders_kaish_compact_cwd_and_jobs_within_width() {
        let mut s = snap();
        s.cwd = "/work/deep/tree/with/many/nested/segments/crates/kaijutsu-tui".into();
        s.jobs.push(ReplJobInfo {
            id: 1,
            kind: ReplJobKind::Kaish,
            status: "Running".into(),
            command: "sleep 30".into(),
            current: true,
        });
        let repl = ReplState::from_snapshot(s, "kaijutsu-tui".into());
        let palette = Palette::builtin();
        let line = repl.render_separator(76, &palette);
        let rendered: String = line.spans.iter().map(|sp| sp.content.as_ref()).collect();
        assert_eq!(display_width(&rendered), 76, "{rendered:?}");
        assert!(rendered.contains("kaish · /…/"), "{rendered:?}");
        assert!(rendered.contains("kaijutsu-tui"), "{rendered:?}");
        assert!(rendered.contains("1 job"), "{rendered:?}");
    }
}
