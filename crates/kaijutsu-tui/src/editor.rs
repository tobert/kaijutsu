//! Full-screen vi surface over a kernel-owned editor session.
//!
//! Forwards keys in kernel vi notation via `kaijutsu_client::editor_outbox`
//! and renders the pushed [`EditorState`]; `ZZ`/`ZQ`/`:q` close via `EditorClosed`.
//! Pure frame building except [`enter`]/[`abandon`]/[`take_screen`].

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use kaijutsu_client::EditorState;
use kaijutsu_present::kaish::compact_path;
use kaijutsu_present::source_layout::{
    LayoutOptions, Row, SourceLine, SourceLines, cell_of, layout_line,
};
use kaijutsu_present::source_style::{SourceSpan, is_markdown_path, markdown_source_spans};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::present::Palette;
use crate::width::{display_width, ellipsize};

/// Active screen surface: either conversation or a full-screen surface.
#[derive(Default)]
pub enum ScreenMode {
    /// Transcript, band, and overlays.
    #[default]
    Conversation,
    /// A kernel-owned vi session.
    Editor(EditorScreen),
    /// A frozen diff.
    Diff(crate::diff::DiffScreen),
    /// A frozen ABC sheet music score (`Ctrl+A s`).
    Score(Box<crate::score::ScoreScreen>),
}

impl ScreenMode {
    /// Whether a full-screen surface has the screen. The key path
    /// early-returns on this for every key the `Ctrl+A` prefix does not
    /// claim, `Ctrl+C` included ([`route_key`]).
    pub fn is_full_screen(&self) -> bool {
        !matches!(self, ScreenMode::Conversation)
    }

    /// The live editor session, when one is on screen.
    pub fn editor(&self) -> Option<&EditorScreen> {
        match self {
            ScreenMode::Editor(e) => Some(e),
            _ => None,
        }
    }

    pub fn editor_mut(&mut self) -> Option<&mut EditorScreen> {
        match self {
            ScreenMode::Editor(e) => Some(e),
            _ => None,
        }
    }
}

/// One kernel editor session, and where the viewport sits over its buffer.
pub struct EditorScreen {
    /// The kernel session handle — the currency of `editor_keys`.
    pub session: u64,
    /// The latest renderer-facing snapshot, seeded from the `onEditorOpen`
    /// signal and kept fresh by the `subscribeEditor` push. Its `path` is the
    /// current file, which `:n` and `:N` move.
    pub state: EditorState,
    /// Char offset of the first char of the top display row. An offset rather
    /// than a row number, so a new width finds the same place again.
    top: usize,
    /// First cell drawn of an unwrapped line.
    left: usize,
    /// The file `top`, `left`, `text` and `spans` belong to; `:n` moves
    /// `state.path`.
    path: String,
    /// The text as of the last frame, to see where an edit moved `top`.
    text: String,
    /// Markdown styles of `text`, kept while it is unchanged: every cursor
    /// move replaces `state` whole. `None` until a Markdown file is framed.
    spans: Option<Vec<SourceSpan>>,
}

impl EditorScreen {
    pub fn new(session: u64, state: EditorState) -> Self {
        Self {
            session,
            path: state.path.clone(),
            text: state.text.clone(),
            state,
            top: 0,
            left: 0,
            spans: None,
        }
    }

    /// Bring what is kept between frames up to date with `state`.
    fn follow_state(&mut self) {
        if self.path != self.state.path {
            self.path.clone_from(&self.state.path);
            self.text.clone_from(&self.state.text);
            self.top = 0;
            self.left = 0;
            self.spans = None;
        } else if self.text != self.state.text {
            self.top = follow_edit(&self.text, &self.state.text, self.top);
            self.text.clone_from(&self.state.text);
            self.spans = None;
        }
        if !is_markdown_path(&self.path) {
            self.spans = None;
        } else if self.spans.is_none() {
            self.spans = Some(markdown_source_spans(&self.text));
        }
    }
}

/// Where the char offset `top`, a row start in `old`, belongs in `new`.
///
/// The edit is what lies between the two texts' common prefix and suffix. One
/// before `top` moves it along, and one after it changes nothing. One that
/// covers it keeps the same line there if it adds and removes no lines, and
/// otherwise leaves it where the change begins.
fn follow_edit(old: &str, new: &str, top: usize) -> usize {
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let shorter = a.len().min(b.len());
    let mut prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let mut suffix = a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count();
    if prefix + suffix > shorter {
        // Text inserted or deleted beside a repeat of itself (the same
        // indentation, say) could sit anywhere in the overlap. Whole lines are
        // the likelier edit, so take a line start when the overlap has one.
        let line = a[..prefix].iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
        if line >= shorter - suffix {
            prefix = line;
        }
        suffix = shorter - prefix;
    }
    // Shared lead or trail bytes can end either run inside a char.
    while !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    while !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    let chars = |text: &str| text.chars().count();
    let start = chars(&old[..prefix]);
    let removed_to = start + chars(&old[prefix..old_end]);
    let added_to = start + chars(&new[prefix..new_end]);
    if removed_to < top {
        top - removed_to + added_to
    } else if removed_to == top {
        // The edit touches the top row. A top that began a line keeps showing
        // that line from its start. A continuation row stays with text typed
        // into its line, and moves past whole lines.
        if old[..old_end].is_empty() || old[..old_end].ends_with('\n') {
            let line = new[..new_end].rfind('\n').map_or(0, |at| at + 1);
            chars(&new[..line])
        } else if new[prefix..new_end].contains('\n') {
            added_to
        } else {
            start
        }
    } else if start < top && old[prefix..old_end].matches('\n').count() == new[prefix..new_end].matches('\n').count() {
        // Lines changed in place on both sides of the top, as `:%s` does: the
        // same line stays there.
        let (mut line, mut col) = (0, 0);
        for ch in old.chars().take(top) {
            (line, col) = if ch == '\n' { (line + 1, 0) } else { (line, col + 1) };
        }
        let mut lines = new.split('\n').map(chars);
        let line_start: usize = lines.by_ref().take(line).map(|len| len + 1).sum();
        line_start + col.min(lines.next().unwrap_or(0))
    } else {
        start.min(top)
    }
}

/// Rows the editor reserves below the buffer: the mode line and the `:`-line.
const CHROME_LINES: u16 = 2;

/// What one editor frame draws.
pub struct EditorFrame {
    pub lines: Vec<Line<'static>>,
    /// Where the terminal's cursor goes, in cells within the frame.
    pub cursor: (u16, u16),
}

const TAB_WIDTH: usize = 8;
/// The line-number gutter's least width, its trailing space included.
const MIN_GUTTER: usize = 4;
/// The gutter is dropped when it would leave fewer text cells than this.
const MIN_TEXT_BESIDE_GUTTER: usize = 20;

/// A display row: its one-based source line, and its index among that line's
/// rows. Ordered as painted.
type RowAt = (usize, usize);

/// The source's display rows, laid out a line at a time as they are asked for.
struct LaidLines<'a> {
    source: SourceLines<'a>,
    options: LayoutOptions,
    lines: HashMap<usize, Vec<Row>>,
}

impl LaidLines<'_> {
    /// The rows of a line that exists. There is at least one.
    fn rows(&mut self, number: usize) -> &[Row] {
        let (source, options) = (&self.source, self.options);
        self.lines.entry(number).or_insert_with(|| {
            let line = source.get(number).expect("a row position names a source line");
            layout_line(line, options)
        })
    }

    /// The row holding a char offset, and the offset's cell on it.
    fn find(&mut self, offset: usize) -> (RowAt, usize) {
        let number = self.source.at(offset).number;
        let options = self.options;
        let (row, col) = cell_of(self.rows(number), offset, options);
        ((number, row), col)
    }

    fn above(&mut self, (line, row): RowAt) -> Option<RowAt> {
        if row > 0 {
            Some((line, row - 1))
        } else if line > 1 {
            Some((line - 1, self.rows(line - 1).len() - 1))
        } else {
            None
        }
    }

    fn below(&mut self, (line, row): RowAt) -> Option<RowAt> {
        if row + 1 < self.rows(line).len() {
            Some((line, row + 1))
        } else {
            (line < self.source.count()).then_some((line + 1, 0))
        }
    }
}

/// Build one editor frame: the buffer, the mode line, and the `:`-line.
///
/// Takes `&mut` because the scroll offsets are moved here — the cursor is
/// kernel state and the viewport follows it, so the same call that draws the
/// cursor is the one that decides which rows are on screen.
pub fn editor_frame(
    screen: &mut EditorScreen,
    width: u16,
    height: u16,
    palette: &Palette,
) -> EditorFrame {
    screen.follow_state();
    let body_h = height.saturating_sub(CHROME_LINES).max(1) as usize;
    let cols = width.max(1) as usize;
    let cursor = usize::try_from(screen.state.cursor).unwrap_or(usize::MAX);
    let wrap = is_markdown_path(&screen.state.path);

    let source = SourceLines::new(&screen.state.text);
    let digits = source.count().to_string().len();
    let mut gutter = (digits + 1).max(MIN_GUTTER);
    if cols < gutter + MIN_TEXT_BESIDE_GUTTER {
        gutter = 0;
    }
    let text_w = cols - gutter;
    let mut laid = LaidLines {
        source,
        options: LayoutOptions { width: text_w, tab_width: TAB_WIDTH, wrap },
        lines: HashMap::new(),
    };

    // Keep the cursor on screen without recentering on every keystroke: move
    // the window only when the cursor leaves it, the way vi does. `highest`
    // is the earliest top that still shows the cursor, found by walking up
    // from it so a long jump lays out only a screenful.
    let (cursor_row, cursor_col) = laid.find(cursor);
    let mut highest = cursor_row;
    for _ in 1..body_h {
        match laid.above(highest) {
            Some(row) => highest = row,
            None => break,
        }
    }
    let (mut top, _) = laid.find(screen.top);
    if cursor_row < top || top < highest {
        top = if cursor_row < top { cursor_row } else { highest };
        screen.top = laid.rows(top.0)[top.1].source.start;
    }

    if wrap {
        screen.left = 0;
    } else {
        // The whole cluster under the cursor, or the one cell past the end.
        let cursor_w = laid.rows(cursor_row.0)[cursor_row.1]
            .clusters
            .iter()
            .find(|cluster| cluster.source.contains(&cursor))
            .map_or(1, |cluster| cluster.width)
            .min(text_w);
        if cursor_col < screen.left {
            screen.left = cursor_col;
        } else if cursor_col + cursor_w > screen.left + text_w {
            screen.left = cursor_col + cursor_w - text_w;
        }
    }

    let visible: Vec<RowAt> = std::iter::successors(Some(top), |&row| laid.below(row))
        .take(body_h)
        .collect();
    let start = laid.rows(top.0)[top.1].source.start;
    let end = visible
        .last()
        .map_or(0, |&(line, row)| laid.rows(line)[row].source.end);
    let paint = RowPaint {
        gutter,
        left: screen.left,
        width: text_w,
        // Only the spans that reach the rows on screen.
        styles: screen
            .spans
            .iter()
            .flatten()
            .filter(|span| span.source.end > start && span.source.start <= end)
            .collect(),
        selected: screen.state.selection.as_ref().map_or(&[], |s| &s.spans),
        palette,
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height as usize);
    for &(number, index) in &visible {
        let line = laid.source.get(number).expect("a visible row names a source line");
        let rows = laid.rows(number);
        lines.push(paint.buffer_row(&rows[index], line, index + 1 == rows.len()));
    }
    // vi's empty-line marker, so "past the end" is never mistaken for a run of
    // blank lines in the file.
    lines.resize(body_h, Line::from(Span::styled("~", palette.editor_filler())));

    let line = laid.source.at(cursor);
    let char_col = (cursor - line.start).min(line.text.chars().count());
    let mode = mode_line(screen, line.number, char_col, cols, palette);
    let (strip, strip_cursor) = strip_line(&screen.state, cols, palette);
    // A short screen has rows for only some of these. An active `:` line or
    // message outranks the mode line. Only the `:` line, which takes the
    // cursor, may replace the last buffer row.
    let typing = screen.state.command_line.is_some();
    let active = typing || screen.state.message.is_some();
    match (height as usize).saturating_sub(body_h) {
        0 if typing => lines = vec![strip],
        0 => {}
        1 => lines.push(if active { strip } else { mode }),
        _ => lines.extend([mode, strip]),
    }

    let (x, y) = match strip_cursor {
        Some(col) => (col, height.saturating_sub(1) as usize),
        None => (
            gutter + cursor_col - screen.left,
            visible.iter().position(|&row| row == cursor_row).unwrap_or(0),
        ),
    };
    let cursor = (
        (x.min(width.saturating_sub(1) as usize)) as u16,
        (y.min(height.saturating_sub(1) as usize)) as u16,
    );
    EditorFrame { lines, cursor }
}

/// What every buffer row of one frame is painted with.
struct RowPaint<'a> {
    gutter: usize,
    left: usize,
    width: usize,
    styles: Vec<&'a SourceSpan>,
    selected: &'a [Range<usize>],
    palette: &'a Palette,
}

impl RowPaint<'_> {
    fn is_selected(&self, source: &Range<usize>) -> bool {
        self.selected.iter().any(|span| overlaps(span, source))
    }

    /// One display row of `line`, with its gutter.
    ///
    /// Cells inside the selection take the selection style over the source's.
    /// A selected line break draws as one blank cell past the line's last
    /// cluster, as in vim, so a selected empty line still shows.
    fn buffer_row(&self, row: &Row, line: SourceLine<'_>, last: bool) -> Line<'static> {
        let palette = self.palette;
        let mut spans: Vec<Span<'static>> = Vec::new();
        if self.gutter > 0 {
            let number = if row.continuation { String::new() } else { line.number.to_string() };
            let digits = self.gutter - 1;
            spans.push(Span::styled(format!("{number:>digits$} "), palette.editor_filler()));
        }
        // Group neighboring cells of one style into one span, the gutter aside.
        let mut run = String::new();
        let mut run_style = Style::new();
        let mut push = |text: &str, style: Style| {
            if style != run_style && !run.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut run), run_style));
            }
            run_style = style;
            run.push_str(text);
        };
        for cluster in row.clip(self.left, self.width) {
            let mut style = self
                .styles
                .iter()
                .filter(|span| overlaps(&span.source, &cluster.source))
                .fold(palette.editor_text(), |style, span| {
                    style.patch(palette.editor_source(span.tone))
                });
            if self.is_selected(&cluster.source) {
                style = style.patch(palette.editor_selection());
            }
            push(&cluster.text, style);
        }
        if last {
            let newline = line.start + line.text.chars().count();
            // A full wrapped row has no cell left for it.
            if self.is_selected(&(newline..newline + 1))
                && row.width() >= self.left
                && row.width() - self.left < self.width
            {
                push(" ", palette.editor_text().patch(palette.editor_selection()));
            }
        }
        if !run.is_empty() {
            spans.push(Span::styled(run, run_style));
        }
        Line::from(spans)
    }
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// One line of chrome text as a row of cells: tabs and control characters get
/// the buffer's stand-ins, and a clip never splits a glyph.
fn one_row(text: &str) -> Row {
    let options = LayoutOptions { width: 1, tab_width: TAB_WIDTH, wrap: false };
    layout_line(SourceLine { number: 1, start: 0, text }, options).remove(0)
}

/// The `width` cells of `row` from cell `left`.
fn cells(row: &Row, left: usize, width: usize) -> String {
    row.clip(left, width).into_iter().map(|cluster| cluster.text).collect()
}

/// A path in `room` cells. The file name outlasts the directories.
fn shorten_path(path: &str, room: usize) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let compact = compact_path(path, None, room);
    if compact.ends_with(name) { compact } else { ellipsize(name, room) }
}

/// `foo.kai (2 of 5) [+]                 -- INSERT --   12,3`
///
/// The `(2 of 5)` is the current file's place in the session's argument
/// list, shown only when the list holds more than one file. A narrow row
/// shortens the path first, then drops the list place, then the mode label.
fn mode_line(
    screen: &EditorScreen,
    line: usize,
    char_col: usize,
    cols: usize,
    palette: &Palette,
) -> Line<'static> {
    let state = &screen.state;
    let args = (state.arg_index as usize, state.arg_count as usize);
    let place = kaijutsu_types::editor::arg_position_label(args.0, args.1)
        .map(|place| format!(" {place}"))
        .unwrap_or_default();
    let dirty = if state.dirty { " [+]" } else { "" };
    let position = format!("{line},{}", char_col + 1);
    let labeled = match state.mode.as_deref() {
        Some(mode) if !mode.is_empty() => format!("{mode}   {position}"),
        _ => position.clone(),
    };
    let marks = format!("{place}{dirty}");
    // One cell always separates the two ends.
    let fits = |marks: &str, right: &str| display_width(marks) + display_width(right) < cols;
    let (marks, right) = if fits(&marks, &labeled) {
        (marks.as_str(), &labeled)
    } else if fits(dirty, &labeled) {
        (dirty, &labeled)
    } else {
        (dirty, &position)
    };
    let room = cols.saturating_sub(display_width(marks) + display_width(right) + 1);
    let path = shorten_path(&state.path, room);
    let left = format!("{path}{marks}");
    let left = if path.is_empty() { left.trim_start() } else { &left };
    let gap = cols.saturating_sub(display_width(left) + display_width(right));
    let text = format!("{left}{}{right}", " ".repeat(gap));
    Line::from(Span::styled(cells(&one_row(&text), 0, cols), palette.editor_status()))
}

/// The bottom row: the `:`-line while command mode is active, otherwise the
/// transient message, otherwise blank.
///
/// Returns the column the terminal cursor belongs in when the `:`-line owns
/// it. A command wider than the row shows its tail, where the cursor is.
fn strip_line(state: &EditorState, cols: usize, palette: &Palette) -> (Line<'static>, Option<usize>) {
    if let Some(command) = &state.command_line {
        let row = one_row(command);
        let left = (row.width() + 1).saturating_sub(cols);
        return (
            Line::from(Span::styled(cells(&row, left, cols), palette.editor_command())),
            Some(row.width() - left),
        );
    }
    match &state.message {
        Some(message) => (
            Line::from(Span::styled(cells(&one_row(message), 0, cols), palette.editor_message())),
            None,
        ),
        None => (Line::from(String::new()), None),
    }
}

/// Translate one crossterm key into the kernel's vi notation, or `None` for a
/// key the notation cannot express.
///
/// The vocabulary is `kaijutsu-editor`'s `parse_keys`: a literal char, `<lt>`
/// for `<`, `<Esc>`, `<CR>`, `<BS>`, `<Tab>`, `<Del>`, the arrows, `<Home>`,
/// `<End>`, `<PageUp>`, `<PageDown>`, a bare space, and `<C-x>` chords. A
/// function key has no token, and `parse_keys` silently drops an unknown one,
/// so it is refused here instead of being sent and swallowed. So is a
/// navigation key with Ctrl, Alt or Shift held: the bare token would be a
/// different key.
pub fn key_notation(key: &KeyEvent) -> Option<String> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let named = match key.code {
        KeyCode::Esc => Some("<Esc>"),
        KeyCode::Enter => Some("<CR>"),
        KeyCode::Backspace => Some("<BS>"),
        KeyCode::Tab => Some("<Tab>"),
        _ => None,
    };
    if let Some(n) = named {
        return Some(n.to_string());
    }
    let navigation = match key.code {
        KeyCode::Left => Some("<Left>"),
        KeyCode::Right => Some("<Right>"),
        KeyCode::Up => Some("<Up>"),
        KeyCode::Down => Some("<Down>"),
        KeyCode::Home => Some("<Home>"),
        KeyCode::End => Some("<End>"),
        KeyCode::PageUp => Some("<PageUp>"),
        KeyCode::PageDown => Some("<PageDown>"),
        KeyCode::Delete => Some("<Del>"),
        _ => None,
    };
    if let Some(n) = navigation {
        let held = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT;
        return (!key.modifiers.intersects(held)).then(|| n.to_string());
    }
    let KeyCode::Char(c) = key.code else {
        return None;
    };
    if ctrl {
        return Some(format!("<C-{}>", c.to_ascii_lowercase()));
    }
    if c == '<' {
        return Some("<lt>".to_string());
    }
    Some(c.to_string())
}

/// An open the kernel pushed to this player.
///
/// Arrives as `onEditorOpen` on the editor subscription, which the kernel
/// sends only to the principal that opened the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorOpen {
    pub state: EditorState,
}

// Screen-mode transitions (pure on `App`)

/// Where a key goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRoute {
    /// The full-screen surface takes the key, including `Ctrl+C`; only claimed
    /// `Ctrl+A` prefix chords bypass it.
    FullScreen,
    /// The prefix machine and the compose line.
    Prefix,
}

/// Which way this client's next key goes.
pub fn route_key(app: &crate::app::App, claimed: bool) -> KeyRoute {
    if app.screen.is_full_screen() && !claimed {
        KeyRoute::FullScreen
    } else {
        KeyRoute::Prefix
    }
}

/// Land an open: the alternate screen's editor takes over.
pub fn enter_editor(app: &mut crate::app::App, open: EditorOpen) {
    app.screen = ScreenMode::Editor(EditorScreen::new(open.state.session, open.state));
}

/// Apply an editor push. Returns whether the frame changed.
///
/// `EditorClosed` is what `:q`, `ZZ` and `ZQ` produce: the kernel alone knows
/// the mode, so it alone decides a quit, and this is where the conversation
/// comes back. A push for another session is not ours — several sessions can be
/// open at once and the channel is kernel-wide.
pub fn apply_push(app: &mut crate::app::App, event: &kaijutsu_client::ServerEvent) -> bool {
    use kaijutsu_client::ServerEvent;
    match event {
        ServerEvent::EditorStateChanged { state } => apply_state(app, state.clone()),
        ServerEvent::EditorOpen { state } => {
            enter_editor(app, EditorOpen { state: state.clone() });
            true
        }
        ServerEvent::EditorClosed { session_id } => {
            if app.screen.editor().is_some_and(|s| s.session == *session_id) {
                app.screen = ScreenMode::Conversation;
                return true;
            }
            app.parked_screens
                .retain(|_, parked| !parked.editor().is_some_and(|s| s.session == *session_id));
            false
        }
        _ => false,
    }
}

/// Take a session's new state, pushed or answered, onto the screen that
/// holds it. A session parked under another context keeps its state
/// current too. Returns whether the screen on view changed.
pub fn apply_state(app: &mut crate::app::App, state: EditorState) -> bool {
    if let Some(screen) = app.screen.editor_mut()
        && screen.session == state.session
    {
        screen.state = state;
        return true;
    }
    for parked in app.parked_screens.values_mut() {
        if let Some(screen) = parked.editor_mut()
            && screen.session == state.session
        {
            screen.state = state;
            return false;
        }
    }
    false
}

/// A connection that will not come back cannot carry an editor session's
/// keystrokes. Give the conversation back with a notice rather than leaving
/// a buffer that echoes nothing. Returns whether the screen changed.
pub fn leave_on_disconnect(
    app: &mut crate::app::App,
    status: &kaijutsu_client::ConnectionStatus,
) -> bool {
    if !matches!(status, kaijutsu_client::ConnectionStatus::Terminal { .. })
        || !app.screen.is_full_screen()
    {
        return false;
    }
    app.screen = ScreenMode::Conversation;
    app.parked_screens.clear();
    app.note("kernel connection ended; left the editor");
    true
}

/// The screen this client falls back to when the kernel disowns a session.
///
/// A kernel restart leaves the sessions gone while the persisted kernel id is
/// unchanged, so the reconnect looks ordinary and only the next `editor_keys`
/// call reports it. Returns whether the screen changed.
pub fn leave_on_session_lost(app: &mut crate::app::App, notice: &str) -> bool {
    if !app.screen.is_full_screen() {
        return false;
    }
    app.screen = ScreenMode::Conversation;
    app.note(notice.to_string());
    true
}

/// Match `editor: no such session N` so kernel restarts evict stale sessions
/// without letting transient RPC errors kill a live editor.
pub fn is_session_lost(error: &str) -> bool {
    kaijutsu_types::editor::is_no_such_session(error)
}

/// Whether this process holds the alternate screen. [`take_screen`] sets it
/// and [`abandon`] clears it, so the panic hook can give the screen back
/// from a place that has no handle to it.
static ENTERED: AtomicBool = AtomicBool::new(false);

/// Enter the alternate screen (raw mode must already be enabled).
pub fn take_screen() -> io::Result<()> {
    crossterm::execute!(
        io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        crossterm::cursor::Show
    )?;
    ENTERED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Give the alternate screen back, if this process holds it; a no-op
/// otherwise. `LeaveAlternateScreen` is not sent blind: xterm restores the
/// saved cursor on `?1049l` whether or not the alternate buffer was in use,
/// which would move the shell's prompt to a stale row.
pub fn abandon() {
    if ENTERED.swap(false, Ordering::SeqCst) {
        let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)] // a span list holding one `Range` is the intended value
mod tests {
    use super::*;
    use kaijutsu_types::editor::{EditorSelection, SelectionShape};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::{Color, Modifier};
    use ratatui::widgets::Paragraph;

    fn state(text: &str, cursor: u64) -> EditorState {
        EditorState {
            session: 7,
            text: text.to_string(),
            cursor,
            mode: None,
            dirty: false,
            command_line: None,
            message: None,
            selection: None,
            path: "notes.kai".to_string(),
            arg_index: 0,
            arg_count: 1,
        }
    }

    fn screen(text: &str, cursor: u64) -> EditorScreen {
        EditorScreen::new(7, state(text, cursor))
    }

    /// Render a frame through a real ratatui backend and return its rows, so
    /// the test sees what a terminal would.
    fn rows(screen: &mut EditorScreen, width: u16, height: u16) -> Vec<String> {
        let palette = Palette::builtin();
        let frame = editor_frame(screen, width, height, &palette);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|f| f.render_widget(Paragraph::new(frame.lines), f.area()))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// Which cells of the first `rows` buffer rows carry the selection's
    /// background, as `(column, row)`.
    fn selected_cells(screen: &mut EditorScreen, width: u16, height: u16, rows: u16) -> Vec<(u16, u16)> {
        let palette = Palette::builtin();
        let frame = editor_frame(screen, width, height, &palette);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|f| f.render_widget(Paragraph::new(frame.lines), f.area()))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let selected = palette.editor_selection().bg.expect("the selection style sets a background");
        (0..rows)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .filter(|&(x, y)| buffer[(x, y)].bg == selected)
            .collect()
    }

    fn select(shape: SelectionShape, spans: Vec<std::ops::Range<usize>>) -> Option<EditorSelection> {
        Some(EditorSelection { shape, spans })
    }

    #[test]
    fn a_charwise_selection_highlights_only_its_cells() {
        let mut s = screen("alpha\nbeta", 1);
        s.state.selection = select(SelectionShape::Charwise, vec![1..4]);
        assert_eq!(selected_cells(&mut s, 12, 5, 2), vec![(1, 0), (2, 0), (3, 0)]);
    }

    /// The line break is one cell past the line's last char, as in vim.
    #[test]
    fn a_selection_across_a_line_break_marks_the_break_cell() {
        let mut s = screen("ab\ncd", 1);
        s.state.selection = select(SelectionShape::Charwise, vec![1..4]);
        assert_eq!(selected_cells(&mut s, 12, 5, 2), vec![(1, 0), (2, 0), (0, 1)]);
    }

    #[test]
    fn an_empty_selected_line_shows_one_cell() {
        let mut s = screen("a\n\nb", 0);
        s.state.selection = select(SelectionShape::Linewise, vec![0..3]);
        assert_eq!(selected_cells(&mut s, 12, 6, 3), vec![(0, 0), (1, 0), (0, 1)]);
    }

    #[test]
    fn a_blockwise_selection_highlights_each_span() {
        let mut s = screen("abcd\nx\nefgh", 1);
        s.state.selection = select(SelectionShape::Blockwise, vec![1..3, 8..10]);
        assert_eq!(selected_cells(&mut s, 12, 6, 3), vec![(1, 0), (2, 0), (1, 2), (2, 2)]);
    }

    /// Columns scrolled off the left keep their offsets: the highlight moves
    /// with the text, not with the screen.
    #[test]
    fn a_horizontally_scrolled_row_keeps_its_highlight_on_its_text() {
        let mut s = screen("0123456789", 9);
        s.state.selection = select(SelectionShape::Charwise, vec![6..8]);
        // A 5-column window holding the cursor at 9 shows columns 5..10.
        assert_eq!(selected_cells(&mut s, 5, 4, 1), vec![(1, 0), (2, 0)]);
    }

    #[test]
    fn no_selection_draws_no_highlight() {
        let mut s = screen("alpha\nbeta", 1);
        assert!(selected_cells(&mut s, 12, 5, 2).is_empty());
    }

    #[test]
    fn the_buffer_draws_with_the_mode_line_under_it() {
        let mut s = screen("alpha\nbeta\n", 0);
        let out = rows(&mut s, 24, 5);
        assert_eq!(out[0], "  1 alpha");
        assert_eq!(out[1], "  2 beta");
        assert_eq!(out[2], "  3");
        assert!(out[3].starts_with("notes.kai"), "mode line: {:?}", out[3]);
        assert!(out[3].ends_with("1,1"), "mode line: {:?}", out[3]);
    }

    #[test]
    fn rows_past_the_end_of_the_buffer_are_tildes() {
        let mut s = screen("only\n", 0);
        let out = rows(&mut s, 24, 6);
        // "only", the empty line after the terminator, then fillers.
        assert_eq!(out[2], "~");
        assert_eq!(out[3], "~");
    }

    #[test]
    fn the_cursor_lands_on_its_row_and_column() {
        // Offset 8 is 'e' on the second line of "alpha\nbeta".
        let mut s = screen("alpha\nbeta", 8);
        let palette = Palette::builtin();
        let frame = editor_frame(&mut s, 24, 6, &palette);
        assert_eq!(frame.cursor, (6, 1));
    }

    #[test]
    fn a_cursor_past_the_end_lands_at_the_end() {
        let mut s = screen("ab", 99);
        assert_eq!(painted(&mut s, 24, 4).1, (6, 0));
        assert!(rows(&mut s, 24, 4)[2].ends_with("1,3"));
    }

    #[test]
    fn the_mode_label_and_the_dirty_marker_reach_the_mode_line() {
        let mut s = screen("x", 0);
        s.state.mode = Some("-- INSERT --".to_string());
        s.state.dirty = true;
        let out = rows(&mut s, 40, 4);
        assert!(out[2].starts_with("notes.kai [+]"), "{:?}", out[2]);
        assert!(out[2].contains("-- INSERT --"), "{:?}", out[2]);
    }

    /// A session over several files shows the current file's place in the
    /// argument list after its path; a single file shows none.
    #[test]
    fn the_argument_list_position_reaches_the_mode_line() {
        let mut s = screen("x", 0);
        s.state.path = "b.rs".to_string();
        s.state.arg_index = 1;
        s.state.arg_count = 5;
        s.state.dirty = true;
        let out = rows(&mut s, 40, 4);
        assert!(out[2].starts_with("b.rs (2 of 5) [+]"), "{:?}", out[2]);

        s.state.arg_count = 1;
        s.state.arg_index = 0;
        let out = rows(&mut s, 40, 4);
        assert!(out[2].starts_with("b.rs [+]"), "{:?}", out[2]);
    }

    #[test]
    fn the_command_line_owns_the_bottom_row_and_the_cursor() {
        let mut s = screen("x", 0);
        s.state.command_line = Some(":wq".to_string());
        let palette = Palette::builtin();
        let frame = editor_frame(&mut s, 40, 4, &palette);
        assert_eq!(frame.cursor, (3, 3), "cursor sits after the typed command");
        let out = rows(&mut s, 40, 4);
        assert_eq!(out[3], ":wq");
    }

    #[test]
    fn a_message_draws_when_no_command_is_active() {
        let mut s = screen("x", 0);
        s.state.message = Some("E492: Not an editor command: frobnicate".to_string());
        let out = rows(&mut s, 60, 4);
        assert!(out[3].starts_with("E492"), "{:?}", out[3]);
    }

    /// The `:`-line wins the bottom row: a stale message must not shadow the
    /// command the user is typing.
    #[test]
    fn the_command_line_beats_a_message() {
        let mut s = screen("x", 0);
        s.state.message = Some("E37".to_string());
        s.state.command_line = Some(":q".to_string());
        let out = rows(&mut s, 40, 4);
        assert_eq!(out[3], ":q");
    }

    #[test]
    fn the_window_follows_the_cursor_down_and_back_up() {
        let text = (0..40).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        let mut s = screen(&text, 0);
        let palette = Palette::builtin();
        // Row 0 with a 6-row body: no scroll.
        let frame = editor_frame(&mut s, 20, 8, &palette);
        assert_eq!(frame.cursor.1, 0);
        assert_eq!(s.top, 0);

        // Put the cursor on row 20 and redraw.
        s.state.cursor = text
            .chars()
            .enumerate()
            .filter(|(_, c)| *c == '\n')
            .nth(19)
            .map(|(i, _)| i as u64 + 1)
            .expect("20 newlines");
        editor_frame(&mut s, 20, 8, &palette);
        assert_eq!(s.top as u64, line_start(&text, 15), "the window scrolled to hold row 20");

        // Back to row 0.
        s.state.cursor = 0;
        editor_frame(&mut s, 20, 8, &palette);
        assert_eq!(s.top, 0);
    }

    #[test]
    fn a_long_line_scrolls_horizontally_to_keep_the_cursor_visible() {
        let text = "x".repeat(200);
        let mut s = screen(&text, 150);
        let palette = Palette::builtin();
        let frame = editor_frame(&mut s, 20, 4, &palette);
        assert_eq!(s.left, 131);
        assert_eq!(frame.cursor.0, 19);
    }

    // ── display cells ───────────────────────────────────────────────────────

    /// A screen over a Markdown file, which wraps.
    fn markdown(text: &str, cursor: u64) -> EditorScreen {
        let mut s = screen(text, cursor);
        s.state.path = "notes.md".to_string();
        s
    }

    /// The painted cells and the terminal cursor of one frame.
    fn painted(screen: &mut EditorScreen, width: u16, height: u16) -> (Buffer, (u16, u16)) {
        let frame = editor_frame(screen, width, height, &Palette::builtin());
        let cursor = frame.cursor;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|f| f.render_widget(Paragraph::new(frame.lines), f.area()))
            .expect("draw");
        (terminal.backend().buffer().clone(), cursor)
    }

    fn numbered_lines(count: usize) -> String {
        (0..count).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n")
    }

    /// Char offset of the start of a zero-based line.
    fn line_start(text: &str, line: usize) -> u64 {
        text.split('\n').take(line).map(|l| l.chars().count() as u64 + 1).sum()
    }

    #[test]
    fn a_tab_indents_and_the_cursor_follows_it() {
        let mut s = screen("\tx\ty", 1);
        assert_eq!(rows(&mut s, 40, 4)[0], "  1         x       y");
        assert_eq!(painted(&mut s, 40, 4).1, (12, 0));
    }

    #[test]
    fn wide_glyphs_move_the_cursor_two_cells_each() {
        let mut s = screen("漢字x", 2);
        let (buffer, cursor) = painted(&mut s, 40, 4);
        assert_eq!(cursor, (8, 0));
        assert_eq!(buffer[cursor].symbol(), "x");
    }

    #[test]
    fn a_combining_mark_and_a_joined_emoji_are_one_cluster_each() {
        let mut s = screen("e\u{301}👨\u{200d}👩\u{200d}👧x", 7);
        let (buffer, cursor) = painted(&mut s, 40, 4);
        assert_eq!(cursor, (7, 0));
        assert_eq!(buffer[cursor].symbol(), "x");
        assert_eq!(buffer[(4, 0)].symbol(), "e\u{301}");
    }

    /// The path picks wrapping, and `:n` changes the path between frames.
    #[test]
    fn markdown_wraps_and_other_files_scroll() {
        let text = "word ".repeat(10);
        let mut s = screen(&text, 0);
        s.state.path = "main.rs".to_string();
        assert_eq!(rows(&mut s, 30, 5)[1], "~");
        s.state.path = "README.md".to_string();
        assert_eq!(rows(&mut s, 30, 5)[1], "    word word word word word");
        s.state.path = "main.rs".to_string();
        assert_eq!(rows(&mut s, 30, 5)[1], "~");
    }

    #[test]
    fn the_cursor_lands_on_a_continuation_row() {
        let mut s = markdown("aaaaaaaaaa bbbbbbbbbb cccc", 22);
        let (buffer, cursor) = painted(&mut s, 24, 6);
        assert_eq!(cursor, (15, 1));
        assert_eq!(buffer[cursor].symbol(), "c");
        // The position stays the source line and char column.
        assert!(rows(&mut s, 24, 6)[4].ends_with("1,23"));
    }

    #[test]
    fn a_line_taller_than_the_screen_scrolls_by_row() {
        let text = (0..80).map(|i| format!("t{i:03}")).collect::<Vec<_>>().join(" ");
        let mut s = markdown(&text, 0);
        assert_eq!(rows(&mut s, 24, 6)[0], "  1 t000 t001 t002 t003");
        // 4 tokens a row, 20 rows, 4 on screen.
        s.state.cursor = text.len() as u64 - 1;
        let out = rows(&mut s, 24, 6);
        assert_eq!(out[0], "    t064 t065 t066 t067");
        assert_eq!(out[3], "    t076 t077 t078 t079");
        assert_eq!(painted(&mut s, 24, 6).1.1, 3);
        // Moving inside the window leaves it still.
        s.state.cursor = 66 * 5;
        assert_eq!(rows(&mut s, 24, 6)[0], "    t064 t065 t066 t067");
        assert_eq!(painted(&mut s, 24, 6).1, (14, 0));
        // One row above the window moves it by one row.
        s.state.cursor = 60 * 5;
        assert_eq!(rows(&mut s, 24, 6)[0], "    t060 t061 t062 t063");
        s.state.cursor = 0;
        assert_eq!(rows(&mut s, 24, 6)[0], "  1 t000 t001 t002 t003");
    }

    #[test]
    fn a_resize_keeps_the_top_place() {
        let text = (0..80).map(|i| format!("t{i:03}")).collect::<Vec<_>>().join(" ");
        let mut s = markdown(&text, text.len() as u64 - 1);
        rows(&mut s, 40, 6);
        // The top row of the wide layout: 7 tokens a row, 12 rows, rows 8..12 shown.
        s.state.cursor = 56 * 5;
        let wide = rows(&mut s, 40, 6);
        assert!(wide[0].starts_with("    t056"), "{wide:?}");
        let narrow = rows(&mut s, 29, 6);
        assert!(narrow[0].contains("t056"), "{narrow:?}");
        assert_eq!(rows(&mut s, 40, 6), wide);
    }

    #[test]
    fn a_jump_across_a_long_file_and_back() {
        let text = numbered_lines(20_000);
        let mut s = screen(&text, 0);
        rows(&mut s, 40, 8);
        s.state.cursor = line_start(&text, 19_999);
        let out = rows(&mut s, 40, 8);
        assert_eq!(out[0], "19995 line19994");
        assert_eq!(out[5], "20000 line19999");
        assert_eq!(painted(&mut s, 40, 8).1, (6, 5));
        s.state.cursor = 0;
        assert_eq!(rows(&mut s, 40, 8)[0], "    1 line0");
    }

    #[test]
    fn horizontal_scroll_shows_the_whole_cluster_and_the_end_cell() {
        // Cursor on the wide glyph at cells 10..12 of a 12-cell line.
        let mut s = screen("0123456789漢", 10);
        let (buffer, cursor) = painted(&mut s, 11, 4);
        assert_eq!(s.left, 1);
        assert_eq!(cursor, (9, 0));
        assert_eq!(buffer[cursor].symbol(), "漢");
        s.state.cursor = 11;
        assert_eq!(painted(&mut s, 11, 4).1, (10, 0));
        assert_eq!(s.left, 2);
    }

    /// A wide glyph is one styled cell here: the terminal paints both of its
    /// cells in that style, and ratatui's buffer leaves the second blank.
    #[test]
    fn a_selection_covers_a_tabs_cells_and_a_wide_glyph() {
        let mut s = screen("a\tb", 1);
        s.state.selection = select(SelectionShape::Charwise, vec![1..2]);
        let tab: Vec<_> = (5..12).map(|x| (x, 0)).collect();
        assert_eq!(selected_cells(&mut s, 40, 4, 1), tab);
        let mut s = screen("a漢b", 1);
        s.state.selection = select(SelectionShape::Charwise, vec![1..2]);
        assert_eq!(selected_cells(&mut s, 40, 4, 1), vec![(5, 0)]);
    }

    #[test]
    fn a_selection_marks_the_line_break_after_the_last_cluster() {
        let mut s = screen("漢\ncd", 0);
        s.state.selection = select(SelectionShape::Charwise, vec![0..3]);
        assert_eq!(selected_cells(&mut s, 40, 5, 2), vec![(4, 0), (6, 0), (4, 1)]);
    }

    #[test]
    fn a_selection_follows_a_wrap() {
        let mut s = markdown("aaaaaaaaaa bbbbbbbbbbbbbbb", 9);
        s.state.selection = select(SelectionShape::Charwise, vec![9..13]);
        assert_eq!(selected_cells(&mut s, 24, 5, 2), vec![(13, 0), (14, 0), (4, 1), (5, 1)]);
    }

    #[test]
    fn a_full_wrapped_row_gets_no_extra_cell_for_its_line_break() {
        let mut s = markdown(&format!("{}\nb", "a".repeat(20)), 19);
        s.state.selection = select(SelectionShape::Charwise, vec![19..22]);
        assert_eq!(selected_cells(&mut s, 24, 5, 2), vec![(23, 0), (4, 1)]);
        let frame = editor_frame(&mut s, 24, 5, &Palette::builtin());
        assert_eq!(frame.lines[0].width(), 24);
    }

    #[test]
    fn markdown_is_styled_and_painted_as_written() {
        let text = "# Title **b**\n> q [l](u) *e* ~~s~~ `c`";
        let mut s = markdown(text, 0);
        let (buffer, _) = painted(&mut s, 60, 5);
        let out = rows(&mut s, 60, 5);
        assert_eq!(out[0], "  1 # Title **b**");
        assert_eq!(out[1], "  2 > q [l](u) *e* ~~s~~ `c`");
        let heading = Palette::builtin().span(kaijutsu_present::markdown::SpanTone::Heading);
        assert_eq!(Some(buffer[(4, 0)].fg), heading.fg);
        assert!(buffer[(4, 0)].modifier.contains(Modifier::BOLD));
        let modifier = |needle: &str| {
            let at = out[1].find(needle).expect("painted") as u16;
            buffer[(at, 1)].modifier
        };
        assert!(modifier("[l]").contains(Modifier::UNDERLINED));
        assert!(modifier("*e*").contains(Modifier::ITALIC));
        assert!(modifier("~~s").contains(Modifier::CROSSED_OUT));
        assert_eq!(Some(buffer[(4, 1)].fg), Palette::builtin().editor_filler().fg, "a quote is dim");
        let code = Palette::builtin().span(kaijutsu_present::markdown::SpanTone::Code);
        assert_eq!(Some(buffer[(out[1].find('`').unwrap() as u16, 1)].fg), code.fg);

        // The selection paints over the source style.
        s.state.selection = select(SelectionShape::Charwise, vec![0..1]);
        let (buffer, _) = painted(&mut s, 60, 5);
        assert_eq!(Some(buffer[(4, 0)].bg), Palette::builtin().editor_selection().bg);
        assert_eq!(Some(buffer[(4, 0)].fg), heading.fg);

        // An edit restyles; another file type is not styled.
        s.state.selection = None;
        s.state.text = "Title".to_string();
        assert_eq!(painted(&mut s, 60, 5).0[(4, 0)].fg, Color::Reset);
        s.state.text = "# Title".to_string();
        assert_eq!(Some(painted(&mut s, 60, 5).0[(4, 0)].fg), heading.fg);
        s.state.path = "a.rs".to_string();
        assert_eq!(painted(&mut s, 60, 5).0[(4, 0)].fg, Color::Reset);
    }

    #[test]
    fn the_gutter_numbers_source_lines_only() {
        let mut s = markdown("aaaaaaaaaa bbbbbbbbbbbbbbb\nx", 0);
        let out = rows(&mut s, 24, 6);
        assert_eq!(out[..4], ["  1 aaaaaaaaaa", "    bbbbbbbbbbbbbbb", "  2 x", "~"]);
        let (buffer, _) = painted(&mut s, 24, 6);
        assert_eq!(Some(buffer[(2, 0)].fg), Palette::builtin().editor_filler().fg);
    }

    #[test]
    fn a_narrow_screen_drops_the_gutter() {
        let mut s = screen("alpha", 0);
        assert_eq!(rows(&mut s, 24, 4)[0], "  1 alpha");
        assert_eq!(rows(&mut s, 23, 4)[0], "alpha");
    }

    #[test]
    fn a_narrow_mode_line_shortens_the_path_and_keeps_the_marker() {
        let mut s = screen("x", 0);
        s.state.path = "/work/project/very/deep/directory/notes.kai".to_string();
        s.state.dirty = true;
        s.state.mode = Some("-- INSERT --".to_string());
        let line = &rows(&mut s, 34, 4)[2];
        assert!(line.contains("notes.kai [+]"), "{line:?}");
        assert!(line.contains("-- INSERT --") && line.ends_with("1,1"), "{line:?}");
        for width in [14, 9] {
            let line = &rows(&mut s, width, 4)[2];
            assert!(line.contains("[+]") && line.ends_with("1,1"), "{width}: {line:?}");
        }
    }

    #[test]
    fn a_long_command_line_shows_its_tail() {
        let mut s = screen("x", 0);
        s.state.command_line = Some(format!(":e {}漢END", "x".repeat(50)));
        assert!(rows(&mut s, 20, 4)[3].ends_with("END"));
        assert_eq!(painted(&mut s, 20, 4).1, (19, 3));
        s.state.command_line = Some(":漢".to_string());
        assert_eq!(painted(&mut s, 20, 4).1, (3, 3));
    }

    #[test]
    fn a_message_is_clipped_between_glyphs() {
        let mut s = screen("x", 0);
        s.state.message = Some("\t漢漢漢".to_string());
        assert_eq!(painted(&mut s, 11, 4).0[(8, 3)].symbol(), "漢");
        let frame = editor_frame(&mut s, 11, 4, &Palette::builtin());
        assert_eq!(frame.lines[3].width(), 11);
    }

    #[test]
    fn tiny_frames_keep_the_cursor_inside() {
        let text = "# 漢字\twords and more words\n\ne\u{301}👨\u{200d}👩\u{200d}👧 end\n";
        for width in 1..=12 {
            for height in 1..=4 {
                for path in ["a.md", "a.rs"] {
                    let mut s = screen(text, 0);
                    s.state.path = path.to_string();
                    s.state.dirty = true;
                    s.state.selection = select(SelectionShape::Charwise, vec![0..30]);
                    for cursor in (0..=text.chars().count() as u64 + 1).chain([0]) {
                        s.state.cursor = cursor;
                        let (_, (x, y)) = painted(&mut s, width, height);
                        assert!(x < width && y < height, "{width}x{height} {path} {cursor}");
                    }
                    s.state.command_line = Some(":漢字漢字漢字".to_string());
                    let (_, (x, y)) = painted(&mut s, width, height);
                    assert!(x < width && y < height, "{width}x{height} {path} command");
                }
            }
        }
    }

    /// `cargo test -p kaijutsu-tui --lib editor::tests::time_a_frame -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn time_a_frame_on_a_long_markdown_text() {
        let text = (0..20_000)
            .map(|i| format!("- item {i} with **strong** text, `code` and a [link](u)"))
            .collect::<Vec<_>>()
            .join("\n");
        let palette = Palette::builtin();
        let mut s = markdown(&text, line_start(&text, 10_000));
        let timed = |s: &mut EditorScreen, what: &str| {
            let start = std::time::Instant::now();
            editor_frame(s, 120, 50, &palette);
            eprintln!("{what}: {:?}", start.elapsed());
        };
        timed(&mut s, "first frame");
        for step in 1..=3 {
            s.state.cursor += 1;
            timed(&mut s, &format!("cursor move {step}"));
        }
        for step in 1..=3 {
            s.state.text.push('x');
            timed(&mut s, &format!("text change {step}"));
        }
        s.state.cursor = text.chars().count() as u64 - 1;
        timed(&mut s, "jump to end");
    }

    // ── the view across edits ───────────────────────────────────────────────

    /// The source text on the first painted row, without its gutter.
    fn first_row(screen: &mut EditorScreen) -> String {
        let (buffer, _) = painted(screen, 40, 8);
        let mut row = String::new();
        let mut x = 4;
        while x < 40 {
            let symbol = buffer[(x, 0)].symbol();
            row.push_str(symbol);
            // The cell after a wide glyph is ratatui's, not the source's.
            x += (crate::width::display_width(symbol) as u16).max(1);
        }
        row.trim().to_string()
    }

    /// Sixty distinct multibyte lines, each long enough to wrap at 36 cells.
    fn long_lines() -> Vec<String> {
        (0..60).map(|i| format!("行{i:02} é🎵 {}", "alpha beta gamma delta ".repeat(2))).collect()
    }

    /// A screen scrolled well into `lines`, the cursor inside the window. In a
    /// wrapped file of long lines the top is a continuation row.
    fn scrolled(lines: &[String], path: &str) -> EditorScreen {
        let text = lines.join("\n");
        let mut s = screen(&text, 0);
        s.state.path = path.to_string();
        for line in [40, 38] {
            s.state.cursor = line_start(&text, line);
            rows(&mut s, 40, 8);
        }
        assert!(painted(&mut s, 40, 8).1.1 > 0, "the cursor is under the top");
        s
    }

    /// Replace the text as a push would, the cursor staying on its own text.
    fn push(screen: &mut EditorScreen, text: String) {
        let tail = screen.state.text.chars().count() as u64 - screen.state.cursor;
        screen.state.cursor = text.chars().count() as u64 - tail;
        screen.state.text = text;
    }

    #[test]
    fn an_edit_above_the_window_keeps_the_view() {
        for path in ["a.rs", "a.md"] {
            let mut lines = long_lines();
            let mut s = scrolled(&lines, path);
            let first = first_row(&mut s);
            let cursor = painted(&mut s, 40, 8).1;
            lines.splice(3..3, ["新しい 🎵".to_string(), "é".to_string()]);
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: insert");
            lines.drain(0..20);
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: delete");
            assert_eq!(painted(&mut s, 40, 8).1, cursor, "{path}: the cursor stays put");
            lines[1] = "短".to_string();
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: replace");
        }
    }

    /// The new line shares its indentation with the top line, so a plain
    /// common prefix would place the insertion inside the top line.
    #[test]
    fn a_line_inserted_or_deleted_against_the_top_keeps_the_top_line() {
        for path in ["a.rs", "a.md"] {
            let mut lines: Vec<String> = (0..60).map(|i| format!("    漢 item {i}")).collect();
            let mut s = scrolled(&lines, path);
            let top = (0..60).find(|&i| lines[i].trim_start() == first_row(&mut s)).expect("top line");
            let first = first_row(&mut s);
            lines.insert(top, "    漢 new".to_string());
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: insert");
            lines.remove(top);
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: delete");
            lines.remove(top - 1);
            push(&mut s, lines.join("\n"));
            assert_eq!(first_row(&mut s), first, "{path}: delete the line above");
        }
    }

    #[test]
    fn an_edit_below_the_top_leaves_the_view() {
        for path in ["a.rs", "a.md"] {
            let mut lines = long_lines();
            let mut s = scrolled(&lines, path);
            let top = s.top;
            lines.insert(50, "é new".to_string());
            lines.remove(45);
            s.state.text = lines.join("\n");
            rows(&mut s, 40, 8);
            assert_eq!(s.top, top, "{path}");
        }
    }

    #[test]
    fn typing_at_the_start_of_the_top_line_does_not_scroll() {
        let short: Vec<String> = (0..60).map(|i| format!("漢 item {i}")).collect();
        for (lines, path) in [(long_lines(), "a.rs"), (long_lines(), "a.md"), (short, "a.md")] {
            let mut s = scrolled(&lines, path);
            let top = s.top;
            s.state.cursor = top as u64;
            rows(&mut s, 40, 8);
            for typed in 0..50 {
                let at = s.state.cursor as usize;
                let mut chars: Vec<char> = s.state.text.chars().collect();
                chars.insert(at, if typed % 5 == 4 { ' ' } else { 'é' });
                s.state.text = chars.into_iter().collect();
                s.state.cursor += 1;
                rows(&mut s, 40, 8);
                assert_eq!(s.top, top, "{path} after {typed}");
            }
        }
    }

    /// A deletion that takes the top row leaves the window where it began.
    #[test]
    fn a_deletion_across_the_top_starts_the_view_at_the_deletion() {
        let mut lines: Vec<String> = (0..60).map(|i| format!("漢 item {i}")).collect();
        let mut s = scrolled(&lines, "a.rs");
        assert_eq!(first_row(&mut s), "漢 item 35");
        s.state.cursor = line_start(&lines.join("\n"), 37);
        lines.drain(30..36);
        push(&mut s, lines.join("\n"));
        assert_eq!(first_row(&mut s), "漢 item 36");
    }

    /// `:%s` changes lines on both sides of the window's top.
    #[test]
    fn a_replace_through_the_whole_file_keeps_the_top_line() {
        let old: String = (1..=9).map(|n| format!("a{n} 漢\n")).collect();
        let new = old.replace('a', "longer");
        let top = old[..old.find("a5").unwrap()].chars().count();
        let want = new[..new.find("longer5").unwrap()].chars().count();
        assert_eq!(follow_edit(&old, &new, top), want);
        assert_eq!(follow_edit(&new, &old, want), top);
        // A continuation row stays in its line, however short that becomes.
        assert_eq!(follow_edit("ab\nabcdef\nab\n", "b\nb\nb\n", 7), 3);
    }

    /// Offsets are chars. `é`/`è` share a lead byte and `é`/`ĩ` a trail byte,
    /// so a byte comparison can end inside a char.
    #[test]
    fn an_edit_moves_the_top_offset_by_chars() {
        for (old, new, top, want) in [
            ("é\nx", "è\nx", 2, 2),
            ("é\nx", "ĩ\nx", 2, 2),
            ("é\nx", "éé\nx", 2, 3),
            ("éé\nx", "é\nx", 3, 2),
            ("aé\nx", "a漢字\nx", 3, 4),
            ("漢\nx", "x", 2, 0),
            ("x", "漢\nx", 0, 2),
            ("漢\nabc", "漢\nac", 3, 3),
            ("漢字abc", "漢zzc", 3, 3),
            ("abc", "", 2, 0),
        ] {
            assert_eq!(follow_edit(old, new, top), want, "{old:?} -> {new:?} top {top}");
        }
    }

    #[test]
    fn another_file_starts_the_view_again() {
        let mut s = scrolled(&long_lines(), "a.rs");
        s.state.path = "b.rs".to_string();
        s.state.cursor = 0;
        rows(&mut s, 40, 8);
        assert_eq!(s.top, 0);
        s.state.path = "a.rs".to_string();
        s.state.text = "short".to_string();
        assert_eq!(rows(&mut s, 40, 8)[0], "  1 short");
    }

    #[test]
    fn a_short_screen_gives_the_command_or_message_the_mode_lines_row() {
        let mut s = screen("alpha", 0);
        assert!(rows(&mut s, 30, 2)[1].starts_with("notes.kai"));
        assert_eq!(rows(&mut s, 30, 1), ["  1 alpha"]);

        s.state.message = Some("E37".to_string());
        assert_eq!(rows(&mut s, 30, 2), ["  1 alpha", "E37"]);
        // The buffer holds the cursor, so a message does not cover it.
        assert_eq!(rows(&mut s, 30, 1), ["  1 alpha"]);

        s.state.command_line = Some(":wq".to_string());
        assert_eq!(rows(&mut s, 30, 2), ["  1 alpha", ":wq"]);
        assert_eq!(painted(&mut s, 30, 2).1, (3, 1));
        assert_eq!(rows(&mut s, 30, 1), [":wq"]);
        assert_eq!(painted(&mut s, 30, 1).1, (3, 0));
    }

    // ── key notation ────────────────────────────────────────────────────────

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn a_literal_char_forwards_as_itself() {
        assert_eq!(key_notation(&press(KeyCode::Char('i'))).as_deref(), Some("i"));
        assert_eq!(key_notation(&press(KeyCode::Char('Z'))).as_deref(), Some("Z"));
        assert_eq!(key_notation(&press(KeyCode::Char(' '))).as_deref(), Some(" "));
    }

    #[test]
    fn named_keys_take_their_tokens() {
        for (code, want) in [
            (KeyCode::Esc, "<Esc>"),
            (KeyCode::Enter, "<CR>"),
            (KeyCode::Backspace, "<BS>"),
            (KeyCode::Tab, "<Tab>"),
        ] {
            assert_eq!(key_notation(&press(code)).as_deref(), Some(want));
        }
    }

    #[test]
    fn a_control_chord_lowercases() {
        let key = KeyEvent::new(KeyCode::Char('W'), KeyModifiers::CONTROL);
        assert_eq!(key_notation(&key).as_deref(), Some("<C-w>"));
    }

    #[test]
    fn navigation_keys_and_less_than_have_tokens() {
        for (code, want) in [
            (KeyCode::Left, "<Left>"),
            (KeyCode::Right, "<Right>"),
            (KeyCode::Up, "<Up>"),
            (KeyCode::Down, "<Down>"),
            (KeyCode::Home, "<Home>"),
            (KeyCode::End, "<End>"),
            (KeyCode::PageUp, "<PageUp>"),
            (KeyCode::PageDown, "<PageDown>"),
            (KeyCode::Delete, "<Del>"),
            (KeyCode::Char('<'), "<lt>"),
        ] {
            assert_eq!(key_notation(&press(code)).as_deref(), Some(want));
        }
    }

    /// `parse_keys` drops an unknown `<...>` token silently, so a key with no
    /// token is refused here rather than sent and swallowed.
    #[test]
    fn keys_the_notation_cannot_express_are_refused() {
        assert_eq!(key_notation(&press(KeyCode::F(3))), None);
        assert_eq!(key_notation(&press(KeyCode::Insert)), None);
        // A modified navigation key is a different key in vim (`<C-Left>`).
        for mods in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SHIFT] {
            assert_eq!(key_notation(&KeyEvent::new(KeyCode::Left, mods)), None);
        }
    }

    // ── session-lost verdict ────────────────────────────────────────────────

    #[test]
    fn no_such_session_is_the_restart_verdict() {
        assert!(is_session_lost("editor: no such session 3"));
        assert!(is_session_lost(
            "RPC error: Cap'n Proto error: Failed: remote exception: \
             Failed: editor: no such session 3"
        ));
    }

    #[test]
    fn a_transient_failure_never_evicts_a_live_editor() {
        assert!(!is_session_lost("connection closed"));
        assert!(!is_session_lost("editor_keys timed out"));
        assert!(!is_session_lost("editor: block not found in 019ef"));
        assert!(!is_session_lost("no such session 7 in the sftp table"), "only the editor's own verdict evicts");
    }

    // ── the open signal ─────────────────────────────────────────────────────

    #[test]
    fn an_open_push_takes_the_screen_with_its_state() {
        let mut app = crate::app::App::new("ann");
        let open = ServerEvent::EditorOpen { state: state("hello\n", 0) };
        assert!(apply_push(&mut app, &open), "an open changes the frame");
        let screen = app.screen.editor().expect("the editor owns the screen");
        assert_eq!(screen.session, 7);
        assert_eq!(app.screen.editor().unwrap().state.text, "hello\n");
    }

    // ── screen mode ─────────────────────────────────────────────────────────

    #[test]
    fn the_conversation_is_not_a_full_screen_surface() {
        assert!(!ScreenMode::Conversation.is_full_screen());
        assert!(ScreenMode::Editor(screen("x", 0)).is_full_screen());
    }

    // ── transitions ─────────────────────────────────────────────────────────

    use kaijutsu_client::{ConnectionStatus, ServerEvent};

    fn app_with_editor() -> crate::app::App {
        let mut app = crate::app::App::new("ann");
        enter_editor(
            &mut app,
            EditorOpen {
                state: state("hello\n", 0),
            },
        );
        app
    }

    #[test]
    fn an_open_signal_takes_the_alternate_screen() {
        let app = app_with_editor();
        assert!(app.screen.is_full_screen());
        let live = app.screen.editor().expect("an editor screen");
        assert_eq!(live.session, 7);
        assert_eq!(live.state.path, "notes.kai");
    }

    #[test]
    fn a_state_push_for_this_session_updates_the_buffer() {
        let mut app = app_with_editor();
        let mut next = state("hello world\n", 5);
        next.dirty = true;
        assert!(apply_push(&mut app, &ServerEvent::EditorStateChanged { state: next }));
        let live = app.screen.editor().expect("still open");
        assert_eq!(live.state.text, "hello world\n");
        assert!(live.state.dirty);
    }

    /// The push channel is kernel-wide, so a sibling's session arrives here
    /// too. It must not overwrite the buffer on screen.
    #[test]
    fn a_state_push_for_another_session_is_not_ours() {
        let mut app = app_with_editor();
        let mut other = state("someone else\n", 0);
        other.session = 99;
        assert!(!apply_push(&mut app, &ServerEvent::EditorStateChanged { state: other }));
        assert_eq!(
            app.screen.editor().expect("still open").state.text,
            "hello\n"
        );
    }

    /// `:q` / `ZZ` / `ZQ` are ordinary keys; the kernel answers them with a
    /// close push, and that is what gives the conversation back.
    #[test]
    fn a_close_push_gives_the_conversation_back() {
        let mut app = app_with_editor();
        assert!(apply_push(&mut app, &ServerEvent::EditorClosed { session_id: 7 }));
        assert!(!app.screen.is_full_screen());
    }

    #[test]
    fn a_close_push_for_another_session_leaves_ours_up() {
        let mut app = app_with_editor();
        assert!(!apply_push(&mut app, &ServerEvent::EditorClosed { session_id: 99 }));
        assert!(app.screen.is_full_screen());
    }

    #[test]
    fn a_terminal_connection_leaves_the_editor_with_a_notice() {
        let mut app = app_with_editor();
        assert!(leave_on_disconnect(
            &mut app,
            &ConnectionStatus::Terminal {
                reason: "kernel gone".to_string()
            }
        ));
        assert!(!app.screen.is_full_screen());
        assert_eq!(app.notice(), Some("kernel connection ended; left the editor"));
    }

    /// A reconnecting connection is not a lost one — the actor retries
    /// forever, and evicting a live editor on a hiccup is the bug.
    #[test]
    fn a_transient_connection_state_keeps_the_editor_up() {
        let mut app = app_with_editor();
        assert!(!leave_on_disconnect(&mut app, &ConnectionStatus::Connecting { attempt: 2 }));
        assert!(app.screen.is_full_screen());
    }

    #[test]
    fn a_lost_session_drops_back_to_the_conversation() {
        let mut app = app_with_editor();
        assert!(leave_on_session_lost(&mut app, "editor session lost"));
        assert!(!app.screen.is_full_screen());
        assert_eq!(app.notice(), Some("editor session lost"));
    }

    // ── parking across a seat switch ────────────────────────────────────────

    /// A seat switch leaves the editor where it is: the other context shows
    /// its conversation, and coming back lands in the same session.
    #[test]
    fn a_seat_switch_parks_the_editor_and_the_way_back_restores_it() {
        let (home, away) = (kaijutsu_types::ContextId::new(), kaijutsu_types::ContextId::new());
        let mut app = app_with_editor();
        app.current = Some(home);
        app.switch_to(away);
        assert!(!app.screen.is_full_screen(), "the other context shows its conversation");
        app.switch_to(home);
        assert_eq!(app.screen.editor().map(|e| e.session), Some(7));
    }

    /// The push channel is kernel-wide, so a parked session keeps its state
    /// current and a close while parked leaves nothing to come back to.
    #[test]
    fn a_parked_session_still_takes_its_pushes() {
        let (home, away) = (kaijutsu_types::ContextId::new(), kaijutsu_types::ContextId::new());
        let mut app = app_with_editor();
        app.current = Some(home);
        app.switch_to(away);
        let mut changed = state("edited\n", 3);
        changed.session = 7;
        assert!(!apply_push(&mut app, &ServerEvent::EditorStateChanged { state: changed }), "off screen: no frame");
        app.switch_to(home);
        assert_eq!(app.screen.editor().map(|e| e.state.cursor), Some(3));

        app.switch_to(away);
        apply_push(&mut app, &ServerEvent::EditorClosed { session_id: 7 });
        app.switch_to(home);
        assert!(!app.screen.is_full_screen(), "the session closed while parked");
    }

    /// The prefix is above the full-screen surface: `Ctrl+A` and the key
    /// after it are never vim's. `Ctrl+A a` is how vim gets its increment.
    #[test]
    fn a_claimed_key_is_the_prefixs_even_over_the_editor() {
        let app = app_with_editor();
        assert_eq!(route_key(&app, false), KeyRoute::FullScreen);
        assert_eq!(route_key(&app, true), KeyRoute::Prefix);
    }

    // ── the key bypass ──────────────────────────────────────────────────────

    #[test]
    fn a_full_screen_surface_takes_every_key_before_the_prefix() {
        let app = app_with_editor();
        assert_eq!(route_key(&app, false), KeyRoute::FullScreen);
        let mut conversation = crate::app::App::new("ann");
        assert_eq!(route_key(&conversation, false), KeyRoute::Prefix);
        conversation.screen = ScreenMode::Editor(screen("x", 0));
        assert_eq!(route_key(&conversation, false), KeyRoute::FullScreen);
    }

    /// `Ctrl+C` in the editor is vim's interrupt, not the quit double-tap,
    /// and vim's increment arrives as `Ctrl+A a`. Both reach the kernel as
    /// notation.
    #[test]
    fn ctrl_a_and_ctrl_c_reach_the_kernel_while_the_editor_is_live() {
        let app = app_with_editor();
        assert_eq!(route_key(&app, false), KeyRoute::FullScreen);
        for (c, want) in [('a', "<C-a>"), ('c', "<C-c>")] {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
            assert_eq!(key_notation(&key).as_deref(), Some(want));
        }
    }
}
