//! Full-screen Message Board browser (`Ctrl+A b`).
//!
//! Pure model + renderer over `kj board` (`docs/board.md`): no RPC, no I/O,
//! no clock. The event loop runs `kj board` verbs off the loop in response to
//! [`BoardsOutcome`] and feeds the decoded `.data` back into [`BoardsModel`].

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use kaijutsu_present::board::{BoardRow, PostRow, TopicRead, TopicRow};

use crate::present::Palette;
use crate::width::{display_width, ellipsize};

/// Virtual board handle showing recent topics across all boards (`kj board recent`).
pub const RECENT_BOARD: &str = "recent";

/// One entry in the boards pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEntry {
    /// Board handle passed to `kj board topics` (`"."`, `"coder/notes"`, or `"recent"`).
    pub handle: String,
    /// Write policy (`open`, `curated`, `locked`, or empty for the virtual `recent` view).
    pub policy: String,
    pub description: String,
}

/// One entry in the topics pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicEntry {
    /// Short topic document id (passed to `kj board read|reply|resolve|reopen|pin|unpin`).
    pub id: String,
    /// Status string (`open`, `pinned`, `resolved`, `archived`).
    pub status: String,
    /// Post count badge (e.g. `"3p"`).
    pub posts: String,
    /// Compact age (e.g. `"4m"`).
    pub age: String,
    /// Slug + optional `[locked]` + title + tags.
    pub summary: String,
}

/// One parsed post in the posts pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostEntry {
    /// 1-based post number (`#1`, `#2`, ...).
    pub number: usize,
    /// Header line (e.g. `#1 @amy (4m)`).
    pub header: String,
    /// Body text, led by a `[re #N]` line when the post answers another.
    pub body: String,
}

/// Which pane currently owns navigation keys (`j`/`k`, `PgUp`/`PgDn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Boards,
    Topics,
    Posts,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Focus::Boards => Focus::Topics,
            Focus::Topics => Focus::Posts,
            Focus::Posts => Focus::Boards,
        }
    }

    fn prev(self) -> Self {
        match self {
            Focus::Boards => Focus::Posts,
            Focus::Topics => Focus::Boards,
            Focus::Posts => Focus::Topics,
        }
    }
}

/// Inline compose prompt at the foot of the posts pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardCompose {
    NewTopicTitle { board: String, title: String },
}

/// What a keystroke asks the event loop to run against the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardsOutcome {
    None,
    Dismiss,
    LoadBoards,
    LoadTopics { board: String },
    LoadPosts { topic_id: String },
    EditPostInVi { topic_id: String, post_number: usize },
    ReplyInVi { topic_id: String, to: Option<usize> },
    NewTopicInVi { board: String, title: String },
    ToggleResolve { topic_id: String, currently_resolved: bool },
    TogglePin { topic_id: String, currently_pinned: bool },
}

/// Pure state for the full-screen message board browser.
#[derive(Debug, Default)]
pub struct BoardsModel {
    pub boards: Vec<BoardEntry>,
    pub board_idx: usize,
    pub topics: Vec<TopicEntry>,
    pub topic_idx: usize,
    /// A topic has been read: tells "(select a topic to read)" from a read
    /// topic with no posts.
    pub posts_loaded: bool,
    pub posts_header: String,
    pub posts: Vec<PostEntry>,
    pub post_idx: usize,
    pub focus: Focus,
    pub compose: Option<BoardCompose>,
    pub status: Option<String>,
    /// What a topic verb says once the reload it triggered has landed; the
    /// reload's own setters would otherwise clear it.
    pub after_reload: Option<String>,
}

impl BoardsModel {
    pub fn new() -> Self {
        Self {
            status: Some("loading boards…".to_string()),
            ..Self::default()
        }
    }

    pub fn selected_board(&self) -> Option<&BoardEntry> {
        self.boards.get(self.board_idx)
    }

    pub fn selected_topic(&self) -> Option<&TopicEntry> {
        self.topics.get(self.topic_idx)
    }

    pub fn selected_post(&self) -> Option<&PostEntry> {
        self.posts.get(self.post_idx)
    }

    pub fn set_boards(&mut self, boards: Vec<BoardEntry>) {
        let prev = self.selected_board().map(|b| b.handle.clone());
        self.boards = boards;
        self.board_idx = prev
            .and_then(|h| self.boards.iter().position(|b| b.handle == h))
            .unwrap_or(0)
            .min(self.boards.len().saturating_sub(1));
        self.status = None;
    }

    pub fn set_topics(&mut self, topics: Vec<TopicEntry>) {
        let prev = self.selected_topic().map(|t| t.id.clone());
        self.topics = topics;
        self.topic_idx = prev
            .and_then(|id| self.topics.iter().position(|t| t.id == id))
            .unwrap_or(0)
            .min(self.topics.len().saturating_sub(1));
        if self.topics.is_empty() {
            self.clear_posts();
            self.status = self.after_reload.take();
        } else {
            self.status = self.after_reload.clone();
        }
    }

    pub fn clear_posts(&mut self) {
        self.posts_loaded = false;
        self.posts_header.clear();
        self.posts.clear();
        self.post_idx = 0;
    }

    /// Show a topic read from the kernel. `now_ms` stamps the post ages.
    pub fn set_posts(&mut self, read: &TopicRead, now_ms: u64) {
        let prev_num = self.selected_post().map(|p| p.number);
        self.posts_header = topic_header(read);
        self.posts = read.posts.iter().map(|p| post_entry(p, now_ms)).collect();
        self.posts_loaded = true;
        self.post_idx = prev_num
            .and_then(|n| self.posts.iter().position(|p| p.number == n))
            .unwrap_or(0)
            .min(self.posts.len().saturating_sub(1));
        self.status = self.after_reload.take();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> BoardsOutcome {
        if key.kind == KeyEventKind::Release {
            return BoardsOutcome::None;
        }
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return BoardsOutcome::None;
        }

        if self.compose.is_some() {
            return self.handle_compose_key(key);
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => BoardsOutcome::Dismiss,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.focus = self.focus.next();
                BoardsOutcome::None
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.focus = self.focus.prev();
                BoardsOutcome::None
            }
            KeyCode::Char('j') | KeyCode::Down => self.step(1),
            KeyCode::Char('k') | KeyCode::Up => self.step(-1),
            KeyCode::PageDown => self.step(10),
            KeyCode::PageUp => self.step(-10),
            KeyCode::Home | KeyCode::Char('g') => self.jump_start(),
            KeyCode::End | KeyCode::Char('G') => self.jump_end(),
            KeyCode::Enter => match self.focus {
                Focus::Boards => {
                    self.focus = Focus::Topics;
                    self.selected_board()
                        .map(|b| BoardsOutcome::LoadTopics { board: b.handle.clone() })
                        .unwrap_or(BoardsOutcome::None)
                }
                Focus::Topics => {
                    self.focus = Focus::Posts;
                    self.selected_topic()
                        .map(|t| BoardsOutcome::LoadPosts { topic_id: t.id.clone() })
                        .unwrap_or(BoardsOutcome::None)
                }
                Focus::Posts => self.edit_selected_post(),
            },
            KeyCode::Char('e') => self.edit_selected_post(),
            KeyCode::Char('r') => match self.focus {
                Focus::Boards => BoardsOutcome::LoadBoards,
                Focus::Topics => self
                    .selected_board()
                    .map(|b| BoardsOutcome::LoadTopics { board: b.handle.clone() })
                    .unwrap_or(BoardsOutcome::LoadBoards),
                Focus::Posts => self
                    .selected_topic()
                    .map(|t| BoardsOutcome::LoadPosts { topic_id: t.id.clone() })
                    .unwrap_or(BoardsOutcome::LoadBoards),
            },
            KeyCode::Char('R') => {
                if let Some(topic) = self.selected_topic() {
                    let to = (self.focus == Focus::Posts)
                        .then(|| self.selected_post().map(|p| p.number))
                        .flatten();
                    BoardsOutcome::ReplyInVi {
                        topic_id: topic.id.clone(),
                        to,
                    }
                } else {
                    self.status = Some("select a topic to reply to".to_string());
                    BoardsOutcome::None
                }
            }
            KeyCode::Char('n') => {
                if let Some(board) = self.selected_board() {
                    if board.handle == RECENT_BOARD {
                        self.status = Some("select a board (not 'recent') to post a new topic".to_string());
                    } else {
                        self.compose = Some(BoardCompose::NewTopicTitle {
                            board: board.handle.clone(),
                            title: String::new(),
                        });
                        self.focus = Focus::Posts;
                    }
                } else {
                    self.status = Some("no board selected".to_string());
                }
                BoardsOutcome::None
            }
            KeyCode::Char('x') => match self.selected_topic() {
                Some(t) => BoardsOutcome::ToggleResolve {
                    topic_id: t.id.clone(),
                    currently_resolved: t.status == "resolved",
                },
                None => BoardsOutcome::None,
            },
            KeyCode::Char('p') => match self.selected_topic() {
                Some(t) => BoardsOutcome::TogglePin {
                    topic_id: t.id.clone(),
                    currently_pinned: t.status == "pinned",
                },
                None => BoardsOutcome::None,
            },
            _ => BoardsOutcome::None,
        }
    }

    fn edit_selected_post(&mut self) -> BoardsOutcome {
        let Some(topic) = self.selected_topic() else {
            self.status = Some("select a topic to edit".to_string());
            return BoardsOutcome::None;
        };
        let Some(post) = self.selected_post() else {
            self.status = Some("no post selected to edit".to_string());
            return BoardsOutcome::None;
        };
        BoardsOutcome::EditPostInVi {
            topic_id: topic.id.clone(),
            post_number: post.number,
        }
    }

    fn handle_compose_key(&mut self, key: KeyEvent) -> BoardsOutcome {
        let Some(compose) = self.compose.take() else {
            return BoardsOutcome::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.status = Some("cancelled".to_string());
                BoardsOutcome::None
            }
            KeyCode::Enter => match compose {
                BoardCompose::NewTopicTitle { board, title } => {
                    let title = title.trim().to_string();
                    if title.is_empty() {
                        self.status = Some("topic title is empty".to_string());
                        BoardsOutcome::None
                    } else {
                        BoardsOutcome::NewTopicInVi { board, title }
                    }
                }
            },
            KeyCode::Backspace => {
                let mut next = compose;
                match &mut next {
                    BoardCompose::NewTopicTitle { title, .. } => {
                        title.pop();
                    }
                }
                self.compose = Some(next);
                BoardsOutcome::None
            }
            KeyCode::Char(c) => {
                let mut next = compose;
                match &mut next {
                    BoardCompose::NewTopicTitle { title, .. } => {
                        title.push(c);
                    }
                }
                self.compose = Some(next);
                BoardsOutcome::None
            }
            _ => {
                self.compose = Some(compose);
                BoardsOutcome::None
            }
        }
    }

    fn step(&mut self, delta: isize) -> BoardsOutcome {
        match self.focus {
            Focus::Boards => {
                if self.boards.is_empty() {
                    return BoardsOutcome::None;
                }
                let prev = self.board_idx;
                let max = self.boards.len() - 1;
                self.board_idx = (self.board_idx as isize + delta).clamp(0, max as isize) as usize;
                if self.board_idx != prev {
                    self.selected_board()
                        .map(|b| BoardsOutcome::LoadTopics { board: b.handle.clone() })
                        .unwrap_or(BoardsOutcome::None)
                } else {
                    BoardsOutcome::None
                }
            }
            Focus::Topics => {
                if self.topics.is_empty() {
                    return BoardsOutcome::None;
                }
                let prev = self.topic_idx;
                let max = self.topics.len() - 1;
                self.topic_idx = (self.topic_idx as isize + delta).clamp(0, max as isize) as usize;
                if self.topic_idx != prev {
                    self.selected_topic()
                        .map(|t| BoardsOutcome::LoadPosts { topic_id: t.id.clone() })
                        .unwrap_or(BoardsOutcome::None)
                } else {
                    BoardsOutcome::None
                }
            }
            Focus::Posts => {
                if !self.posts.is_empty() {
                    let max = self.posts.len() - 1;
                    self.post_idx = (self.post_idx as isize + delta).clamp(0, max as isize) as usize;
                }
                BoardsOutcome::None
            }
        }
    }

    fn jump_start(&mut self) -> BoardsOutcome {
        match self.focus {
            Focus::Boards => self.step(-(self.board_idx as isize)),
            Focus::Topics => self.step(-(self.topic_idx as isize)),
            Focus::Posts => {
                self.post_idx = 0;
                BoardsOutcome::None
            }
        }
    }

    fn jump_end(&mut self) -> BoardsOutcome {
        match self.focus {
            Focus::Boards => self.step(self.boards.len() as isize),
            Focus::Topics => self.step(self.topics.len() as isize),
            Focus::Posts => {
                self.post_idx = self.posts.len().saturating_sub(1);
                BoardsOutcome::None
            }
        }
    }
}

/// The boards pane rows for a `kj board list` result, with the virtual
/// `recent` board appended so cross-board activity is one keypress away.
pub fn board_entries(rows: &[BoardRow]) -> Vec<BoardEntry> {
    let mut out: Vec<BoardEntry> = rows
        .iter()
        .map(|r| BoardEntry {
            handle: r.handle.clone(),
            policy: r.policy.clone(),
            description: r.description.clone(),
        })
        .collect();
    out.push(BoardEntry {
        handle: RECENT_BOARD.to_string(),
        policy: String::new(),
        description: "all recent topics".to_string(),
    });
    out
}

/// The topics pane rows for a `kj board topics|recent` result. `with_path`
/// names each topic by `<board>/<slug>` (the `recent` view, which mixes
/// boards) instead of its slug.
pub fn topic_entries(rows: &[TopicRow], with_path: bool) -> Vec<TopicEntry> {
    rows.iter()
        .map(|t| {
            let name = if with_path { &t.path } else { &t.slug };
            let lock = if t.locked { " [locked]" } else { "" };
            let tags = if t.tags.is_empty() { String::new() } else { format!(" ({})", t.tags.join(", ")) };
            TopicEntry {
                id: t.id.clone(),
                status: t.status.clone(),
                posts: format!("{}p", t.post_count),
                age: t.age.clone(),
                summary: format!("{name}{lock}  \"{}\"{tags}", t.title),
            }
        })
        .collect()
}

fn topic_header(read: &TopicRead) -> String {
    let lock = if read.locked { " [locked]" } else { "" };
    let tags = if read.tags.is_empty() { String::new() } else { format!(" ({})", read.tags.join(", ")) };
    format!("# {} [{}]{lock}{tags}  {}", read.title, read.status, read.short_id)
}

fn post_entry(post: &PostRow, now_ms: u64) -> PostEntry {
    let hidden = if post.excluded { " [hidden]" } else { "" };
    let held = if post.status == "pending" { " [held]" } else { "" };
    let header = format!(
        "#{} @{} ({}){hidden}{held}",
        post.number,
        post.author,
        age_compact(post.created_at, now_ms)
    );
    let body = match post.parent_number {
        Some(n) => format!("[re #{n}]\n{}", post.text.trim_end()),
        None => post.text.trim_end().to_string(),
    };
    PostEntry { number: post.number, header, body }
}

/// Compact age of a millisecond timestamp, as the kernel prints it:
/// `now`, `4m`, `3h`, `2d`.
fn age_compact(created_ms: u64, now_ms: u64) -> String {
    let secs = now_ms.saturating_sub(created_ms) / 1000;
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

// ============================================================================
// RENDER
// ============================================================================

const HINTS_FULL: &str = "Tab pane  j/k move  Enter/e edit in vi  R reply  n new topic  x resolve  p pin  r refresh  q/Esc close";
const HINTS_SHORT: &str = "Tab pane  j/k move  e edit  R reply  n new  r refresh  q close";

/// Draw the full-screen Message Board browser onto `frame`.
pub fn draw_fullscreen(
    frame: &mut ratatui::Frame<'_>,
    model: &BoardsModel,
    notice: Option<&str>,
    armed: bool,
    palette: &Palette,
) {
    let area = frame.area();
    let width = usize::from(area.width.max(1));

    let [header_area, body_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);

    // 1. Header bar
    let board_name = model
        .selected_board()
        .map(|b| b.handle.as_str())
        .unwrap_or("—");
    let topic_part = model
        .selected_topic()
        .map(|t| format!(" › {}", t.id))
        .unwrap_or_default();
    let left = format!(" BOARDS  {board_name}{topic_part}");
    let right = format!("{} boards · {} topics ", model.boards.len(), model.topics.len());
    let right_w = display_width(&right);
    let left_clipped = ellipsize(&left, width.saturating_sub(right_w + 1));
    let gap = width.saturating_sub(display_width(&left_clipped) + right_w);
    let header = Line::from(vec![
        Span::styled(left_clipped, palette.status_active()),
        Span::styled(" ".repeat(gap), palette.status_bar()),
        Span::styled(right, palette.status_bar()),
    ]);
    frame.render_widget(Paragraph::new(header), header_area);

    // 2. Body: left sidebar (boards + topics) | divider | right reader (posts + compose)
    let left_w = (area.width / 3).clamp(24, 44).min(area.width.saturating_sub(2));
    let [left_area, sep_area, right_area] = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(body_area);

    let boards_h = (left_area.height / 3).clamp(4, 10).min(left_area.height);
    let [boards_area, topics_area] = Layout::vertical([
        Constraint::Length(boards_h),
        Constraint::Min(1),
    ])
    .areas(left_area);

    // Boards list
    let boards_lines = render_boards_pane(model, usize::from(boards_area.width), usize::from(boards_area.height), palette);
    frame.render_widget(Paragraph::new(boards_lines), boards_area);

    // Topics list
    let topics_lines = render_topics_pane(model, usize::from(topics_area.width), usize::from(topics_area.height), palette);
    frame.render_widget(Paragraph::new(topics_lines), topics_area);

    // Vertical separator
    let sep_lines: Vec<Line<'static>> = (0..sep_area.height)
        .map(|_| Line::from(Span::styled("│", palette.divider())))
        .collect();
    frame.render_widget(Paragraph::new(sep_lines), sep_area);

    // Right pane: posts reader + optional inline compose bar
    let compose_h: u16 = if model.compose.is_some() { 2 } else { 0 };
    let [posts_area, compose_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(compose_h),
    ])
    .areas(right_area);

    let posts_lines = render_posts_pane(model, usize::from(posts_area.width), usize::from(posts_area.height), palette);
    frame.render_widget(Paragraph::new(posts_lines), posts_area);

    if let Some(compose) = &model.compose {
        let (prompt, value) = match compose {
            BoardCompose::NewTopicTitle { board, title } => (format!("New topic on {board} — title (Enter opens vi): "), title.as_str()),
        };
        let rw = usize::from(compose_area.width.max(1));
        let rule = Line::from(Span::styled("─".repeat(rw), palette.divider()));
        let input_line = Line::from(vec![
            Span::styled(prompt.clone(), palette.status()),
            Span::styled(value.to_string(), palette.compose()),
        ]);
        frame.render_widget(Paragraph::new(vec![rule, input_line]), compose_area);
        let cursor_x = compose_area.x
            + u16::try_from(display_width(&prompt) + display_width(value))
                .unwrap_or(u16::MAX)
                .min(compose_area.width.saturating_sub(1));
        frame.set_cursor_position((cursor_x, compose_area.y + 1));
    }

    // 3. Footer bar
    let footer = if armed {
        crate::status::legend_line(area.width, palette)
    } else if let Some(msg) = model.status.as_deref().or(notice) {
        let clipped = ellipsize(msg, width);
        let pad = width.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled(clipped, palette.status_warning()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ])
    } else if model.compose.is_some() {
        let hint = "Enter submit  Esc cancel";
        let pad = width.saturating_sub(display_width(hint));
        Line::from(vec![
            Span::styled(hint, palette.status_bar()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ])
    } else {
        let hints = if display_width(HINTS_FULL) <= width { HINTS_FULL } else { HINTS_SHORT };
        let clipped = ellipsize(hints, width);
        let pad = width.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled(clipped, palette.status_bar()),
            Span::styled(" ".repeat(pad), palette.status_bar()),
        ])
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn pane_heading(title: &str, focused: bool, width: usize, palette: &Palette) -> Line<'static> {
    let style = if focused {
        palette.status().add_modifier(Modifier::BOLD)
    } else {
        palette.divider()
    };
    let text = format!(" {title}");
    Line::from(Span::styled(ellipsize(&text, width), style))
}

fn render_boards_pane(model: &BoardsModel, width: usize, height: usize, palette: &Palette) -> Vec<Line<'static>> {
    let mut lines = vec![pane_heading("BOARDS", model.focus == Focus::Boards, width, palette)];
    let body_h = height.saturating_sub(1);
    if body_h == 0 {
        return lines;
    }
    if model.boards.is_empty() {
        lines.push(Line::from(Span::styled("  (no boards)", palette.divider())));
        return lines;
    }
    let scroll = scroll_window(model.board_idx, model.boards.len(), body_h);
    for (i, b) in model.boards.iter().enumerate().skip(scroll).take(body_h) {
        let selected = i == model.board_idx;
        let marker = if selected { "› " } else { "  " };
        let policy = if b.policy.is_empty() {
            String::new()
        } else {
            format!(" [{}]", b.policy)
        };
        let raw = format!("{marker}{}{policy}", b.handle);
        let clipped = ellipsize(&raw, width);
        let fill = width.saturating_sub(display_width(&clipped));
        let style = if selected && model.focus == Focus::Boards {
            palette.copy_selection()
        } else if selected {
            palette.status().add_modifier(Modifier::BOLD)
        } else {
            palette.status()
        };
        lines.push(Line::from(Span::styled(format!("{clipped}{}", " ".repeat(fill)), style)));
    }
    lines
}

fn render_topics_pane(model: &BoardsModel, width: usize, height: usize, palette: &Palette) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(Span::styled("─".repeat(width), palette.divider())),
        pane_heading("TOPICS", model.focus == Focus::Topics, width, palette),
    ];
    let body_h = height.saturating_sub(2);
    if body_h == 0 {
        return lines;
    }
    if model.topics.is_empty() {
        lines.push(Line::from(Span::styled("  (no topics)", palette.divider())));
        return lines;
    }
    let scroll = scroll_window(model.topic_idx, model.topics.len(), body_h);
    for (i, t) in model.topics.iter().enumerate().skip(scroll).take(body_h) {
        let selected = i == model.topic_idx;
        let marker = if selected { "› " } else { "  " };
        let badge = match t.status.as_str() {
            "pinned" => "★ ",
            "resolved" => "✓ ",
            "archived" => "· ",
            _ => "",
        };
        let raw = format!("{marker}{badge}{} ({}) {}", t.summary, t.posts, t.age);
        let clipped = ellipsize(&raw, width);
        let fill = width.saturating_sub(display_width(&clipped));
        let style = if selected && model.focus == Focus::Topics {
            palette.copy_selection()
        } else if selected {
            palette.status().add_modifier(Modifier::BOLD)
        } else if t.status == "resolved" || t.status == "archived" {
            palette.divider()
        } else {
            palette.compose()
        };
        lines.push(Line::from(Span::styled(format!("{clipped}{}", " ".repeat(fill)), style)));
    }
    lines
}

fn render_posts_pane(model: &BoardsModel, width: usize, height: usize, palette: &Palette) -> Vec<Line<'static>> {
    let title = model
        .selected_topic()
        .map(|t| format!("POSTS — {}", t.summary))
        .unwrap_or_else(|| "POSTS".to_string());
    let mut lines = vec![pane_heading(&title, model.focus == Focus::Posts, width, palette)];
    let body_h = height.saturating_sub(1);
    if body_h == 0 {
        return lines;
    }
    if !model.posts_loaded {
        lines.push(Line::from(Span::styled("  (select a topic to read)", palette.divider())));
        return lines;
    }

    let mut rendered: Vec<Line<'static>> = Vec::new();
    let mut selected_start = 0usize;
    if !model.posts_header.is_empty() {
        rendered.push(Line::from(Span::styled(
            ellipsize(&model.posts_header, width),
            palette.status().add_modifier(Modifier::BOLD),
        )));
    }
    for (i, post) in model.posts.iter().enumerate() {
        rendered.push(Line::from(String::new()));
        let selected = i == model.post_idx;
        if selected {
            selected_start = rendered.len();
        }
        let marker = if selected { "› " } else { "  " };
        let header_raw = format!("{marker}{}", post.header);
        let clipped = ellipsize(&header_raw, width);
        let fill = width.saturating_sub(display_width(&clipped));
        let header_style = if selected && model.focus == Focus::Posts {
            palette.copy_selection()
        } else if selected {
            palette.status().add_modifier(Modifier::BOLD)
        } else {
            palette.status()
        };
        rendered.push(Line::from(Span::styled(
            format!("{clipped}{}", " ".repeat(fill)),
            header_style,
        )));
        for body_line in post.body.lines() {
            let indented = format!("  {body_line}");
            let style = if body_line.starts_with("[re #") || body_line.starts_with('>') {
                palette.divider()
            } else {
                palette.compose()
            };
            rendered.push(Line::from(Span::styled(ellipsize(&indented, width), style)));
        }
    }

    let scroll = if rendered.len() <= body_h {
        0
    } else {
        selected_start
            .saturating_sub(body_h / 3)
            .min(rendered.len().saturating_sub(body_h))
    };
    lines.extend(rendered.into_iter().skip(scroll).take(body_h));
    lines
}

fn scroll_window(selected: usize, total: usize, view_h: usize) -> usize {
    if total <= view_h || view_h == 0 {
        0
    } else {
        selected.saturating_sub(view_h / 2).min(total.saturating_sub(view_h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn board_row(handle: &str, policy: &str, description: &str) -> BoardRow {
        BoardRow {
            handle: handle.to_string(),
            board_id: "b".repeat(32),
            policy: policy.to_string(),
            description: description.to_string(),
            owner: None,
        }
    }

    fn topic_row(id: &str, status: &str, posts: usize, age: &str, slug: &str, title: &str, tags: &[&str]) -> TopicRow {
        TopicRow {
            id: id.to_string(),
            document_id: id.repeat(4),
            board_id: "b".repeat(32),
            board: "coder/notes".to_string(),
            slug: slug.to_string(),
            path: format!("coder/notes/{slug}"),
            title: title.to_string(),
            status: status.to_string(),
            locked: false,
            tags: tags.iter().map(|t| t.to_string()).collect(),
            post_count: posts,
            last_post_at: 0,
            age: age.to_string(),
        }
    }

    fn post_row(number: usize, author: &str, text: &str, parent: Option<usize>) -> PostRow {
        PostRow {
            number,
            block_id: format!("blk-{number}"),
            author: author.to_string(),
            author_id: "a".repeat(32),
            created_at: 0,
            status: "done".to_string(),
            excluded: false,
            parent_number: parent,
            text: text.to_string(),
        }
    }

    fn topic_read(posts: Vec<PostRow>) -> TopicRead {
        TopicRead {
            document_id: "d".repeat(32),
            short_id: "a1b2c3d4".to_string(),
            board_id: "b".repeat(32),
            slug: "slug".to_string(),
            title: "Hello".to_string(),
            status: "open".to_string(),
            locked: false,
            tags: Vec::new(),
            post_count: posts.len(),
            posts,
        }
    }

    #[test]
    fn board_rows_become_entries_with_recent_appended() {
        let boards = board_entries(&[board_row(".", "open", "context board"), board_row("coder/notes", "curated", "design notes")]);
        assert_eq!(boards.len(), 3);
        assert_eq!(boards[0].handle, ".");
        assert_eq!(boards[0].policy, "open");
        assert_eq!(boards[1].handle, "coder/notes");
        assert_eq!(boards[1].policy, "curated");
        assert_eq!(boards[1].description, "design notes");
        assert_eq!(boards[2].handle, RECENT_BOARD);
        assert_eq!(board_entries(&[]).len(), 1, "no boards still leaves `recent`");
    }

    #[test]
    fn topic_rows_become_entries() {
        let rows = [
            topic_row("a1b2c3d4", "open", 3, "4m", "tui-cleanup", "Make TUI clean", &[]),
            topic_row("e5f60718", "pinned", 1, "2h", "rules", "House rules [v2]  (draft)", &["meta"]),
        ];
        let topics = topic_entries(&rows, false);
        assert_eq!(topics.len(), 2);
        assert_eq!(topics[0].id, "a1b2c3d4");
        assert_eq!(topics[0].status, "open");
        assert_eq!(topics[0].posts, "3p");
        assert_eq!(topics[0].age, "4m");
        assert!(topics[0].summary.contains("Make TUI clean"));
        assert_eq!(topics[1].status, "pinned");
        assert!(
            topics[1].summary.contains("House rules [v2]  (draft)"),
            "brackets and double spaces in a title stay in the title: {}",
            topics[1].summary
        );
        assert!(topic_entries(&rows, true)[0].summary.starts_with("coder/notes/tui-cleanup"));
    }

    #[test]
    fn a_post_body_that_looks_like_a_header_stays_in_its_post() {
        let mut model = BoardsModel::new();
        model.set_posts(&topic_read(vec![post_row(1, "amy", "opening\n#2 is the one\nmore", None)]), 0);
        assert_eq!(model.posts.len(), 1);
        assert_eq!(model.posts[0].body, "opening\n#2 is the one\nmore");
    }

    #[test]
    fn a_reply_names_its_parent() {
        let mut model = BoardsModel::new();
        model.set_posts(&topic_read(vec![post_row(1, "amy", "a", None), post_row(2, "sol", "b", Some(1))]), 0);
        assert_eq!(model.posts[1].body, "[re #1]\nb");
        assert!(model.posts[1].header.starts_with("#2 @sol"));
    }

    #[test]
    fn posts_navigate_to_edit_reply_and_new_topic_in_vi() {
        let mut model = BoardsModel::new();
        model.set_boards(board_entries(&[board_row(".", "open", "context board")]));
        model.set_topics(topic_entries(&[topic_row("a1b2c3d4", "open", 2, "1m", "slug", "Hello", &[])], false));
        model.set_posts(
            &topic_read(vec![
                post_row(1, "amy", "Opening post\nline two\n", None),
                post_row(2, "sol", "Reply body", Some(1)),
            ]),
            0,
        );
        assert_eq!(model.posts.len(), 2);
        assert_eq!(model.posts[0].number, 1);
        assert_eq!(model.posts[0].body, "Opening post\nline two");
        assert_eq!(model.posts[1].number, 2);

        // Move into Posts pane, select post #2, Enter opens vi edit on #2.
        model.focus = Focus::Posts;
        assert_eq!(model.handle_key(press(KeyCode::Char('j'))), BoardsOutcome::None);
        assert_eq!(model.selected_post().map(|p| p.number), Some(2));
        assert_eq!(
            model.handle_key(press(KeyCode::Enter)),
            BoardsOutcome::EditPostInVi {
                topic_id: "a1b2c3d4".to_string(),
                post_number: 2,
            }
        );

        // `R` in Posts pane replies in vi targeting the selected post #2.
        assert_eq!(
            model.handle_key(press(KeyCode::Char('R'))),
            BoardsOutcome::ReplyInVi {
                topic_id: "a1b2c3d4".to_string(),
                to: Some(2),
            }
        );

        // `R` in Topics pane replies to the topic without `--to`.
        model.focus = Focus::Topics;
        assert_eq!(
            model.handle_key(press(KeyCode::Char('R'))),
            BoardsOutcome::ReplyInVi {
                topic_id: "a1b2c3d4".to_string(),
                to: None,
            }
        );

        // New topic flow: `n` prompts for title, Enter launches vi for the body.
        assert_eq!(model.handle_key(press(KeyCode::Char('n'))), BoardsOutcome::None);
        for c in "My Title".chars() {
            model.handle_key(press(KeyCode::Char(c)));
        }
        assert_eq!(
            model.handle_key(press(KeyCode::Enter)),
            BoardsOutcome::NewTopicInVi {
                board: ".".to_string(),
                title: "My Title".to_string(),
            }
        );
    }

    #[test]
    fn draw_fullscreen_renders_all_three_panes_and_footer() {
        let mut model = BoardsModel::new();
        model.set_boards(board_entries(&[board_row(".", "open", "context board")]));
        model.set_topics(topic_entries(&[topic_row("a1b2c3d4", "open", 2, "3m", "tui", "TUI cleanup", &[])], false));
        model.set_posts(&topic_read(vec![post_row(1, "amy", "Let's make it clean.", None)]), 0);

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).expect("backend");
        terminal
            .draw(|frame| draw_fullscreen(frame, &model, None, false, &Palette::tokyo_midnight()))
            .expect("draw");
        let buf = terminal.backend().buffer();
        let screen: Vec<String> = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        assert!(screen[0].contains("BOARDS"), "header: {:?}", screen[0]);
        assert!(screen.iter().any(|l| l.contains("TUI cleanup")), "topic rendered");
        assert!(screen.iter().any(|l| l.contains("Let's make it clean.")), "post rendered");
        assert!(screen.last().unwrap().contains("R reply"), "footer hints");
    }
}
