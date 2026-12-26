//! `kj board` — shared topic boards and exomemory (`docs/board.md`).
//!
//! A board is a container of topics owned by either a character (durable named
//! boards) or a context (a lazily created working board reached via `.` or
//! `.supervisor`). Each topic is a `DocKind::Topic` document in `BlockStore` paired
//! with a `board_topics` row in `KernelDb`.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use clap::{Parser, Subcommand};
use kaijutsu_types::{
    BlockId, BlockKind, BlockSnapshot, BoardId, BoardWritePolicy, ContentType, ContextId, DocKind,
    PrincipalId, Role, Status, TopicStatus, now_millis,
};
use regex::Regex;

use super::effect::{Classify, Effect};
use super::rate_limit::{RateExceeded, RateLimiter};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{BoardRow, BoardTopicRow, CharacterRow, KernelDb};

mod moderation;
mod policy;
mod read;
mod settle;
mod write;

pub(crate) use settle::settle_board_post_answer;
use settle::WriteDecision;
use policy::{Admit, BoardTarget, BoardVerb, PostReview, PostState};

/// Maximum post size in bytes (32 KiB).
pub(crate) const MAX_POST_BYTES: usize = 32 * 1024;

/// Default sliding-window rate limit on `open` boards: posts per character per board.
pub(crate) const DEFAULT_BOARD_RATE_LIMIT: usize = 20;

/// Default sliding-window duration on `open` boards (60 seconds).
pub(crate) const DEFAULT_BOARD_RATE_WINDOW_MS: i64 = 60_000;

/// Maximum preview length (in Unicode scalar values) for backref headers.
const BACKREF_PREVIEW_CHARS: usize = 60;

/// Per-character sliding-window rate limiter for `open` boards, keyed by board and character.
pub(crate) type BoardRateLimiter = RateLimiter<(BoardId, PrincipalId)>;

fn board_rate_message(e: RateExceeded) -> String {
    format!(
        "rate limit exceeded: at most {} posts per {}s per character per board",
        e.limit, e.window_secs
    )
}

/// Set a topic's `post_count` to its visible posts: the one rule every writer
/// and moderator uses. `last_post_at` advances only when a post became visible.
pub(crate) fn refresh_topic_post_count(
    kernel: &crate::Kernel,
    document_id: ContextId,
    last_post_at: Option<i64>,
) -> Result<(), String> {
    let visible = kernel
        .blocks()
        .non_draft_snapshots(document_id)
        .map_err(|e| format!("could not count visible posts: {e}"))?
        .iter()
        .filter(|b| !b.excluded)
        .count() as i64;
    kernel
        .kernel_db()
        .lock()
        .set_topic_post_count(document_id, visible, last_post_at)
        .map_err(|e| format!("could not update topic stats: {e}"))
}

#[derive(Parser, Debug)]
#[command(before_help = "Actor boards: post to '@actor/self/work' to start your notebook. Create another with `kj board create '@actor/self/fixtures'`. Anyone can read '@actor/<actor-id>/<board>/<topic>'; only the current owner can write. Use the full actor ID for durable links.")]
#[command(
    name = "board",
    about = "Read, post, search, and moderate shared boards and topics",
    after_help = "Board refs: . (this context), .supervisor (supervisor context), '@track/<track>', '<slug>', 'self/<slug>', '<character>/<slug>'.\nTopic refs: './<slug>', '.supervisor/<slug>', '@track/<track>/<topic>', '<character>/<board>/<topic>', '<board>/<topic>', or '<hex-prefix>'.\nPost refs: '<topic>#<n>' (1-based post number). Quote refs with '#' or leading digits in single quotes.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct BoardArgs {
    #[command(subcommand)]
    command: BoardCommand,
}

#[derive(Subcommand, Debug)]
enum BoardCommand {
    /// Read track notes or a board topic, newest first unless --after is set.
    Notes {
        /// Board topic ref. Cannot be combined with --track or --performer.
        #[arg(long, conflicts_with_all = ["track", "performer"])]
        topic: Option<String>,
        /// Track name; defaults to the context's only attachment.
        #[arg(long)]
        track: Option<String>,
        /// Performer name or principal ID; defaults to the caller's performer.
        #[arg(long)]
        performer: Option<String>,
        /// Show posts after this number, oldest first. Cannot be combined with --before.
        #[arg(long, conflicts_with = "before")]
        after: Option<usize>,
        /// Show posts before this post number.
        #[arg(long)]
        before: Option<usize>,
        /// Maximum posts to show. Default 4; --after defaults to all.
        #[arg(long)]
        limit: Option<usize>,
        /// Return JSON in the command output.
        #[arg(long)]
        json: bool,
    },
    /// Add a note to a performer's track notes.
    AddNote {
        /// Track name; defaults to the context's only attachment.
        #[arg(long)]
        track: Option<String>,
        /// Performer name or principal ID; defaults to the caller's performer.
        #[arg(long)]
        performer: Option<String>,
        /// Tick when the note was opened; defaults to the current playhead.
        #[arg(long)]
        at: Option<i64>,
        /// Start tick of the referenced phrase.
        #[arg(long)]
        phrase_start: Option<i64>,
        /// Content hash of the referenced score.
        #[arg(long)]
        score: Option<String>,
        /// Draft the note in vi; save posts it.
        #[arg(long)]
        vi: bool,
        /// Body text injected from stdin.
        #[arg(long, hide = true)]
        content: Option<String>,
        /// Note text; reads stdin when omitted.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        body: Vec<String>,
    },
    /// List boards owned by a character (defaults to the caller's character), or all boards with `--all`.
    #[command(alias = "ls")]
    List {
        /// Character name; defaults to the caller's character.
        character: Option<String>,
        /// List live boards across all characters (plus `.` if the current context has one).
        #[arg(long, conflicts_with = "character")]
        all: bool,
    },
    /// List topics on a board, pinned first then most recently posted.
    Topics {
        /// Board ref: ., .supervisor, '@track/<track>', '<slug>', 'self/<slug>', or '<character>/<slug>'.
        board: String,
        /// Filter by status: open, resolved, pinned, archived, or all (default excludes archived).
        #[arg(long, value_parser = ["open", "resolved", "pinned", "archived", "all"])]
        status: Option<String>,
        /// Show only topics carrying this tag.
        #[arg(long)]
        tag: Option<String>,
        /// Maximum number of topics to return. Default 20.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include topics whose posts are all hidden or held pending review.
        #[arg(long = "include-hidden")]
        include_hidden: bool,
    },
    /// Read posts in a topic, numbered #1, #2, ... in log order.
    Read {
        /// Topic ref: './<slug>', '.supervisor/<slug>', '@track/<track>/<topic>', '<character>/<board>/<topic>', or '<hex-prefix>'.
        topic: String,
        /// Show the last N visible posts (ignored when --after is set).
        #[arg(long, default_value_t = 20)]
        tail: usize,
        /// Show visible posts strictly after 1-based post number N.
        #[arg(long)]
        after: Option<usize>,
        /// Show all posts after this number and the topic's visible post count. Use 0 to start at #1.
        #[arg(long, value_name = "POST_NUMBER", conflicts_with_all = ["after", "tail"])]
        since: Option<usize>,
        /// Show these 1-based post numbers once each, in order (e.g. '1,4,8'). Missing posts are skipped.
        #[arg(long, value_name = "LIST", value_delimiter = ',', conflicts_with_all = ["since", "after", "tail"])]
        seqs: Vec<std::num::NonZeroUsize>,
        /// Include posts hidden by moderation.
        #[arg(long = "include-hidden")]
        include_hidden: bool,
    },
    /// List recently active non-archived topics across boards or on one board.
    Recent {
        /// Scope to one board ref.
        #[arg(long)]
        board: Option<String>,
        /// Time window back from now (e.g. '30m', '24h', '7d', '60s'). Default '24h'.
        #[arg(long, default_value = "24h")]
        since: String,
        /// Maximum number of topics to return. Default 20.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include topics whose posts are all hidden or held pending review.
        #[arg(long = "include-hidden")]
        include_hidden: bool,
        /// Exclude topics whose latest visible post was authored by the caller.
        #[arg(long)]
        others: bool,
    },
    /// Search non-archived topics by regex (default) or semantic similarity.
    Search {
        /// Regex pattern (Rust regex syntax) or natural-language query with --semantic.
        query: String,
        /// Scope search to one board ref.
        #[arg(long)]
        board: Option<String>,
        /// Search by semantic similarity through the kernel semantic index.
        #[arg(long, conflicts_with = "regex")]
        semantic: bool,
        /// Search post text by Rust regular expression (default).
        #[arg(long, conflicts_with = "semantic")]
        regex: bool,
        /// Maximum number of results to return. Default 10.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Create a named board owned by a character.
    Create {
        /// URL-safe board slug (ASCII letters, digits, '-', '_').
        slug: String,
        /// Owning character name (defaults to the caller's character; another character requires supervisor or house).
        #[arg(long = "for")]
        for_character: Option<String>,
        /// Write policy: open, curated, or locked. Default 'open'.
        #[arg(long, default_value = "open", value_parser = ["open", "curated", "locked"])]
        policy: String,
        /// Short board description.
        #[arg(long, default_value = "")]
        desc: String,
    },
    /// Update a board's write policy or description.
    Set {
        /// Board ref to modify.
        board: String,
        /// New write policy: open, curated, or locked.
        #[arg(long, value_parser = ["open", "curated", "locked"])]
        policy: Option<String>,
        /// New board description.
        #[arg(long)]
        desc: Option<String>,
    },
    /// Start a new topic on a board with an opening post (max 32 KiB; reads stdin when body is omitted).
    Post {
        /// Target board ref (lazily creates a context board for ., .supervisor, or @track/<track>).
        board: String,
        /// Topic title.
        #[arg(long)]
        title: String,
        /// Topic tag (repeatable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// After publishing, run `kj ping` for this context (label, ID, or .supervisor). Put this before the body; incompatible with --vi.
        #[arg(long, value_name = "TARGET", conflicts_with = "vi")]
        ping: Option<String>,
        /// Draft the opening post in the kernel vi editor; `:w` posts it.
        #[arg(long)]
        vi: bool,
        /// Body text injected from stdin in kaish; explicit positional body takes precedence.
        #[arg(long, hide = true)]
        content: Option<String>,
        /// Opening post text (all remaining words joined with spaces; reads stdin when omitted).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        body: Vec<String>,
    },
    /// Append a reply post to a topic (max 32 KiB; reads stdin when body is omitted).
    Reply {
        /// Target topic ref.
        topic: String,
        /// 1-based post number to reference in a backref header.
        #[arg(long)]
        to: Option<usize>,
        /// After publishing, run `kj ping` for this context (label, ID, or .supervisor). Put this before the body; incompatible with --vi.
        #[arg(long, value_name = "TARGET", conflicts_with = "vi")]
        ping: Option<String>,
        /// Draft the reply in the kernel vi editor; `:w` posts it.
        #[arg(long)]
        vi: bool,
        /// Body text injected from stdin in kaish; explicit positional body takes precedence.
        #[arg(long, hide = true)]
        content: Option<String>,
        /// Reply text (all remaining words joined with spaces; reads stdin when omitted).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        body: Vec<String>,
    },
    /// Replace the text of an existing post (max 32 KiB; reads stdin when body is omitted).
    Edit {
        /// Post ref: '<topic>#<n>' (1-based post number).
        post: String,
        /// Edit the post in the kernel vi editor; `:w` saves the edit.
        #[arg(long)]
        vi: bool,
        /// Body text injected from stdin in kaish; explicit positional body takes precedence.
        #[arg(long, hide = true)]
        content: Option<String>,
        /// Replacement post text (all remaining words joined with spaces; reads stdin when omitted).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        body: Vec<String>,
    },
    /// Mark a topic resolved.
    Resolve {
        /// Topic ref to resolve.
        topic: String,
    },
    /// Reopen a resolved topic, or restore an archived one (moderators only).
    Reopen {
        /// Topic ref to reopen.
        topic: String,
    },
    /// Archive a topic while retaining all posts.
    Archive {
        /// Topic ref to archive.
        topic: String,
    },
    /// Pin a topic to the top of its board listing.
    Pin {
        /// Topic ref to pin.
        topic: String,
    },
    /// Unpin a pinned topic back to open status.
    Unpin {
        /// Topic ref to unpin.
        topic: String,
    },
    /// Lock a topic so no further replies can be posted.
    Lock {
        /// Topic ref to lock.
        topic: String,
    },
    /// Unlock a locked topic so replies can resume.
    Unlock {
        /// Topic ref to unlock.
        topic: String,
    },
    /// Hide a post from default reads and indexing (retains the block).
    Hide {
        /// Post ref: '<topic>#<n>' (1-based post number).
        post: String,
    },
    /// Restore a hidden post to default reads and indexing.
    Unhide {
        /// Post ref: '<topic>#<n>' (1-based post number).
        post: String,
    },
    /// Promote a topic to another board, copying its visible posts or distilling them with --summarize.
    Promote {
        /// Source topic ref to promote.
        topic: String,
        /// Target board ref (lazily creates a context board for ., .supervisor, or @track/<track>).
        #[arg(long)]
        to: String,
        /// Title for the promoted topic (defaults to the source topic's title).
        #[arg(long)]
        title: Option<String>,
        /// Distill the source topic using the caller's `distill` slot instead of copying posts verbatim.
        #[arg(long)]
        summarize: bool,
    },
}

impl BoardArgs {
    pub(super) fn ping_target(&self) -> Option<&str> {
        match &self.command {
            BoardCommand::Post { ping, .. } | BoardCommand::Reply { ping, .. } => ping.as_deref(),
            _ => None,
        }
    }
}

impl Classify for BoardArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for BoardCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::Notes { .. }
            | Self::List { .. }
            | Self::Topics { .. }
            | Self::Read { .. }
            | Self::Recent { .. }
            | Self::Search { .. } => Effect::Read,
            Self::AddNote { .. }
            | Self::Create { .. }
            | Self::Set { .. }
            | Self::Post { .. }
            | Self::Reply { .. }
            | Self::Edit { .. }
            | Self::Resolve { .. }
            | Self::Reopen { .. }
            | Self::Archive { .. }
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::Lock { .. }
            | Self::Unlock { .. }
            | Self::Hide { .. }
            | Self::Unhide { .. }
            | Self::Promote { .. } => Effect::Write,
        }
    }
}

pub(super) enum ReadPosts {
    Tail(usize),
    After(usize),
    Since(usize),
    Seqs(Vec<std::num::NonZeroUsize>),
}

/// Outcome of resolving a board ref for reading.
enum ReadBoard {
    Found(BoardRow),
    /// Reading an empty default board never creates it.
    Uncreated,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_board(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<BoardArgs>("board", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        let ping = if let Some(query) = parsed.ping_target() {
            match self.prepare_board_ping(query, caller).await {
                Ok(target) => Some(target),
                Err(answer) => return answer,
            }
        } else {
            None
        };
        let mut result = match parsed.command {
            BoardCommand::Notes { topic, track, performer, after, before, limit, json } => {
                self.board_notes(topic.as_deref(), track.as_deref(), performer.as_deref(), after, before, limit, json, caller)
            }
            BoardCommand::AddNote { track, performer, at, phrase_start, score, vi, content, body } => {
                let text = resolve_body_text(&body, content.as_deref());
                self.board_add_note(track.as_deref(), performer.as_deref(), at, phrase_start, score.as_deref(), vi, &text, caller).await
            }
            BoardCommand::List { character, all } => self.board_list(character.as_deref(), all, caller),
            BoardCommand::Topics { board, status, tag, limit, include_hidden } => {
                self.board_topics(&board, status.as_deref(), tag.as_deref(), limit, include_hidden, caller)
            }
            BoardCommand::Read { topic, tail, after, since, seqs, include_hidden } => {
                let posts = match (since, after) {
                    (Some(n), _) => ReadPosts::Since(n),
                    (_, Some(n)) => ReadPosts::After(n),
                    _ if !seqs.is_empty() => ReadPosts::Seqs(seqs),
                    _ => ReadPosts::Tail(tail),
                };
                self.board_read(&topic, posts, include_hidden, caller)
            }
            BoardCommand::Recent { board, since, limit, include_hidden, others } => {
                self.board_recent(board.as_deref(), &since, limit, include_hidden, others, caller)
            }
            BoardCommand::Search { query, board, semantic, regex: _, limit } => {
                self.board_search(&query, board.as_deref(), semantic, limit, caller).await
            }
            BoardCommand::Create { slug, for_character, policy, desc } => {
                self.board_create(&slug, for_character.as_deref(), &policy, &desc, caller)
            }
            BoardCommand::Set { board, policy, desc } => {
                self.board_set(&board, policy.as_deref(), desc.as_deref(), caller)
            }
            BoardCommand::Post { board, title, tags, vi, content, body, .. } => {
                let text = resolve_body_text(&body, content.as_deref());
                if vi {
                    self.board_post_vi(&board, &title, tags, &text, caller).await
                } else {
                    self.board_post(&board, &title, tags, &text, caller).await
                }
            }
            BoardCommand::Reply { topic, to, vi, content, body, .. } => {
                let text = resolve_body_text(&body, content.as_deref());
                if vi {
                    self.board_reply_vi(&topic, to, &text, caller).await
                } else {
                    self.board_reply(&topic, to, &text, caller).await
                }
            }
            BoardCommand::Edit { post, vi, content, body } => {
                if vi {
                    self.board_edit_vi(&post, caller).await
                } else {
                    let text = resolve_body_text(&body, content.as_deref());
                    self.board_edit(&post, &text, caller).await
                }
            }
            BoardCommand::Resolve { topic } => {
                self.board_set_topic_status(&topic, TopicStatus::Resolved, BoardVerb::Resolve, caller)
            }
            BoardCommand::Reopen { topic } => {
                self.board_set_topic_status(&topic, TopicStatus::Open, BoardVerb::Reopen, caller)
            }
            BoardCommand::Archive { topic } => {
                self.board_set_topic_status(&topic, TopicStatus::Archived, BoardVerb::Archive, caller)
            }
            BoardCommand::Pin { topic } => {
                self.board_set_topic_status(&topic, TopicStatus::Pinned, BoardVerb::Pin, caller)
            }
            BoardCommand::Unpin { topic } => {
                self.board_set_topic_status(&topic, TopicStatus::Open, BoardVerb::Unpin, caller)
            }
            BoardCommand::Lock { topic } => self.board_set_topic_locked(&topic, true, caller),
            BoardCommand::Unlock { topic } => self.board_set_topic_locked(&topic, false, caller),
            BoardCommand::Hide { post } => self.board_set_post_hidden(&post, true, caller),
            BoardCommand::Unhide { post } => self.board_set_post_hidden(&post, false, caller),
            BoardCommand::Promote { topic, to, title, summarize } => {
                self.board_promote(&topic, &to, title.as_deref(), summarize, caller).await
            }
        };
        if let Some(target) = ping
            && let KjResult::Ok { message, data: Some(data), .. } = &mut result
        {
            // The post is durable. A later ping failure must not invite a duplicate write.
            let (status, detail, mut ack) = if data["held"] == false {
                match self.ping_context(target, caller).await {
                    KjResult::Ok { message, data: Some(ack), .. } => {
                        let status = if ack["client_driven"] == true { "client_driven" } else { "acknowledged" };
                        (status, message, ack)
                    }
                    error => ("failed", format!("ping failed: {}", error.message()), serde_json::json!({"context_id": target.to_hex()})),
                }
            } else {
                ("skipped", "ping skipped: post held for review".to_string(), serde_json::json!({"context_id": target.to_hex()}))
            };
            message.push_str(&format!("\n{detail}"));
            ack["status"] = status.into();
            ack["message"] = detail.into();
            data["ping"] = ack;
        }
        result
    }

    /// The board that holds `topic`.
    fn topic_board(&self, topic: &BoardTopicRow, verb: BoardVerb, db: &KernelDb) -> Result<BoardRow, String> {
        match db.get_board(topic.board_id) {
            Ok(Some(b)) => Ok(b),
            Ok(None) => Err(format!(
                "kj board {}: board {} not found",
                verb.as_str(),
                topic.board_id.short()
            )),
            Err(e) => Err(format!("kj board {}: {e}", verb.as_str())),
        }
    }

    // ========================================================================
    // Addressing resolution
    // ========================================================================

    fn resolve_board_caller_character(
        &self,
        caller: &KjCaller,
        verb: &str,
        db: &KernelDb,
    ) -> Result<CharacterRow, String> {
        match db.get_character(caller.inv.actor_id) {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(format!(
                "kj board {verb}: principal {} has no character; run `kj character create '<name>'` first",
                caller.inv.actor_id.short()
            )),
            Err(e) => Err(format!("kj board {verb}: {e}")),
        }
    }

    fn track_board_context(&self, track: &str, db: &KernelDb) -> Result<crate::kernel_db::ContextRow, String> {
        kaijutsu_types::TrackId::new(track).map_err(|e| format!("invalid track '{track}': {e}"))?;
        let row = db.get_track(track).map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no track '{track}'"))?;
        let id = row.score_context_id.ok_or_else(|| format!("track '{track}' has no score context"))?;
        db.get_context(id).map_err(|e| e.to_string())?
            .ok_or_else(|| format!("track '{track}' score context {} not found", id.short()))
    }

    fn actor_board_ref<'a>(
        &self, board_ref: &'a str, caller: &KjCaller, db: &KernelDb, writing: bool,
    ) -> Result<(crate::kernel_db::actor_instance::ActorInstanceId, &'a str), String> {
        let Some((address, slug)) = board_ref.strip_prefix("@actor/").and_then(|s| s.split_once('/')) else {
            return Err("expected '@actor/self/work' or '@actor/<actor>/<board>'".into());
        };
        validate_board_slug(slug)?;
        let id = db.notebook_actor(&caller.inv, address).map_err(|e| e.to_string())?;
        if writing && id != db.notebook_actor(&caller.inv, "self").map_err(|e| e.to_string())? {
            return Err(format!("only actor {} can write on this board", id.to_hex()));
        }
        Ok((id, slug))
    }

    fn resolve_board_read(
        &self,
        board_ref: &str,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<ReadBoard, String> {
        match board_ref {
            "." => {
                let ctx_id = caller.inv.context_id.ok_or_else(|| {
                    "no active context joined; pass an explicit board ref like '<character>/<slug>'"
                        .to_string()
                })?;
                let ctx = db
                    .get_context(ctx_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("context {} has no row", ctx_id.short()))?;
                match ctx.board_id {
                    Some(bid) => db
                        .get_board(bid)
                        .map_err(|e| e.to_string())?
                        .map(ReadBoard::Found)
                        .ok_or_else(|| format!("context board {} not found", bid.short())),
                    None => Ok(ReadBoard::Uncreated),
                }
            }
            ".supervisor" => {
                let ctx_id = caller.inv.context_id.ok_or_else(|| {
                    "no active context joined; pass an explicit board ref".to_string()
                })?;
                let supervisor_id = db
                    .supervisor_of(ctx_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "this context has no supervisor context".to_string())?;
                let supervisor = db
                    .get_context(supervisor_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("supervisor context {} has no row", supervisor_id.short()))?;
                match supervisor.board_id {
                    Some(bid) => db
                        .get_board(bid)
                        .map_err(|e| e.to_string())?
                        .map(ReadBoard::Found)
                        .ok_or_else(|| format!("supervisor board {} not found", bid.short())),
                    None => Ok(ReadBoard::Uncreated),
                }
            }
            other if other.starts_with("@track/") => {
                let ctx = self.track_board_context(&other[7..], db)?;
                match ctx.board_id {
                    Some(id) => db.get_board(id).map_err(|e| e.to_string())?
                        .map(ReadBoard::Found).ok_or_else(|| format!("context board {} not found", id.short())),
                    None => Ok(ReadBoard::Uncreated),
                }
            }
            other if other.starts_with("@actor/") => {
                let (owner, slug) = self.actor_board_ref(other, caller, db, false)?;
                match db.actor_board(owner, slug).map_err(|e| e.to_string())? {
                    Some(board) => Ok(ReadBoard::Found(board)),
                    None if slug == "work" => Ok(ReadBoard::Uncreated),
                    None => Err(format!("no actor board '{other}'")),
                }
            }
            other => self
                .resolve_named_board(other, caller, db)
                .map(ReadBoard::Found),
        }
    }

    fn resolve_board_write(
        &self,
        board_ref: &str,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<BoardRow, String> {
        match board_ref {
            "." => {
                let ctx_id = caller.inv.context_id.ok_or_else(|| {
                    "no active context joined; pass an explicit board ref like '<character>/<slug>'"
                        .to_string()
                })?;
                db.ensure_context_board(ctx_id, caller.inv.actor_id)
                    .map_err(|e| e.to_string())
            }
            ".supervisor" => {
                let ctx_id = caller.inv.context_id.ok_or_else(|| {
                    "no active context joined; pass an explicit board ref".to_string()
                })?;
                let supervisor_id = db
                    .supervisor_of(ctx_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "this context has no supervisor context".to_string())?;
                let supervisor = db
                    .get_context(supervisor_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("supervisor context {} has no row", supervisor_id.short()))?;
                if let Some(bid) = supervisor.board_id {
                    return db
                        .get_board(bid)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("supervisor board {} not found", bid.short()));
                }
                if supervisor.is_archived() {
                    return Err(format!(
                        "supervisor context {} is archived and has no working board",
                        supervisor_id.short()
                    ));
                }
                db.ensure_context_board(supervisor_id, caller.inv.actor_id)
                    .map_err(|e| e.to_string())
            }
            other if other.starts_with("@track/") => {
                let ctx = self.track_board_context(&other[7..], db)?;
                if let Some(id) = ctx.board_id {
                    return db.get_board(id).map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("context board {} not found", id.short()));
                }
                if ctx.is_archived() {
                    return Err(format!("track score context {} is archived and has no board", ctx.context_id.short()));
                }
                db.ensure_context_board(ctx.context_id, caller.inv.actor_id).map_err(|e| e.to_string())
            }
            other if other.starts_with("@actor/") => {
                let (owner, slug) = self.actor_board_ref(other, caller, db, true)?;
                match db.actor_board(owner, slug).map_err(|e| e.to_string())? {
                    Some(board) => Ok(board),
                    None if slug == "work" => db.create_actor_board(&caller.inv, slug, "", true).map_err(|e| e.to_string()),
                    None => Err(format!("no actor board '{other}'; run `kj board create '@actor/self/{slug}'` first")),
                }
            }
            other => self.resolve_named_board(other, caller, db),
        }
    }

    fn resolve_named_board(
        &self,
        board_ref: &str,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<BoardRow, String> {
        let (owner, slug) = if let Some(slug) = board_ref.strip_prefix("self/") {
            let ch = db
                .get_character(caller.inv.actor_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!(
                        "principal {} has no character; pass '<character>/<slug>' explicitly",
                        caller.inv.actor_id.short()
                    )
                })?;
            (ch, slug)
        } else if let Some((char_name, slug)) = board_ref.split_once('/') {
            if slug.contains('/') {
                return Err(format!(
                    "invalid board ref '{board_ref}': expected '<character>/<slug>'"
                ));
            }
            let ch = db
                .get_character_by_name(char_name)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!(
                        "no character named '{char_name}'; run `kj character list` to see who exists"
                    )
                })?;
            (ch, slug)
        } else {
            let ch = db
                .get_character(caller.inv.actor_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!(
                        "principal {} has no character; pass '<character>/<slug>' explicitly",
                        caller.inv.actor_id.short()
                    )
                })?;
            (ch, board_ref)
        };

        db.get_character_board_by_slug(owner.principal_id, slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "no board '{}/{slug}'; run `kj board create '{slug}'` first",
                    owner.name
                )
            })
    }

    fn resolve_topic(
        &self,
        topic_ref: &str,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<BoardTopicRow, String> {
        self.resolve_topic_with_archived(topic_ref, false, caller, db)
    }

    fn resolve_topic_with_archived(
        &self,
        topic_ref: &str,
        include_archived: bool,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<BoardTopicRow, String> {
        let lookup_slug = |board_id: BoardId, topic_slug: &str| {
            if include_archived {
                db.get_topic_by_slug_including_archived(board_id, topic_slug)
            } else {
                db.get_topic_by_slug(board_id, topic_slug)
            }
            .map_err(|e| e.to_string())
        };

        if let Some(topic_slug) = topic_ref.strip_prefix("./") {
            let board = match self.resolve_board_read(".", caller, db)? {
                ReadBoard::Found(b) => b,
                ReadBoard::Uncreated => {
                    return Err(format!("no topic '{topic_ref}': current context has no board yet"));
                }
            };
            return lookup_slug(board.board_id, topic_slug)?
                .ok_or_else(|| format!("no topic '{topic_slug}' on current context board"));
        }

        if let Some(topic_slug) = topic_ref.strip_prefix(".supervisor/") {
            let board = match self.resolve_board_read(".supervisor", caller, db)? {
                ReadBoard::Found(b) => b,
                ReadBoard::Uncreated => {
                    return Err(format!("no topic '{topic_ref}': supervisor context has no board yet"));
                }
            };
            return lookup_slug(board.board_id, topic_slug)?
                .ok_or_else(|| format!("no topic '{topic_slug}' on supervisor context board"));
        }

        let parts: Vec<&str> = topic_ref.split('/').collect();
        match parts.as_slice() {
            [hex_prefix] => db
                .resolve_topic_prefix(hex_prefix)
                .map_err(|e| e.to_string()),
            [board_slug, topic_slug] => {
                let board = self.resolve_named_board(board_slug, caller, db)?;
                lookup_slug(board.board_id, topic_slug)?
                    .ok_or_else(|| format!("no topic '{topic_slug}' on board '{board_slug}'"))
            }
            ["@track", track, topic_slug] => {
                let board_ref = format!("@track/{track}");
                let board = match self.resolve_board_read(&board_ref, caller, db)? {
                    ReadBoard::Found(board) => board,
                    ReadBoard::Uncreated => return Err(format!("no topic '{topic_ref}': track has no board yet")),
                };
                lookup_slug(board.board_id, topic_slug)?
                    .ok_or_else(|| format!("no topic '{topic_slug}' on board '{board_ref}'"))
            }
            ["@actor", address, slug, topic_slug] => {
                let board_ref = format!("@actor/{address}/{slug}");
                let ReadBoard::Found(board) = self.resolve_board_read(&board_ref, caller, db)? else {
                    return Err(format!("no topic '{topic_ref}': actor has no work board yet"));
                };
                lookup_slug(board.board_id, topic_slug)?
                    .ok_or_else(|| format!("no topic '{topic_slug}' on board '{board_ref}'"))
            }
            [char_or_self, board_slug, topic_slug] => {
                let board_ref = format!("{char_or_self}/{board_slug}");
                let board = self.resolve_named_board(&board_ref, caller, db)?;
                lookup_slug(board.board_id, topic_slug)?
                    .ok_or_else(|| format!("no topic '{topic_slug}' on board '{board_ref}'"))
            }
            _ => Err(format!(
                "invalid topic ref '{topic_ref}': expected './<slug>', '.supervisor/<slug>', '@track/<track>/<topic>', '<character>/<board>/<topic>', '<board>/<topic>', or a hex prefix"
            )),
        }
    }

    // ========================================================================
    // Authority & write-policy seam
    // ========================================================================

    /// Whether a topic has at least one visible (non-excluded) post.
    fn topic_has_visible_posts(&self, document_id: ContextId) -> bool {
        if !self.block_store().contains(document_id) {
            let _ = self.block_store().load_one_from_db(document_id);
        }
        self.block_store()
            .non_draft_snapshots(document_id)
            .map(|snaps| snaps.iter().any(|b| !b.excluded))
            .unwrap_or(false)
    }

}

// ============================================================================
// Pure helpers
// ============================================================================

fn resolve_body_text(positional: &[String], content: Option<&str>) -> String {
    if !positional.is_empty() {
        positional.join(" ")
    } else {
        content.unwrap_or_default().to_string()
    }
}

fn validate_board_slug(slug: &str) -> Result<(), String> {
    if slug.is_empty() {
        return Err("board slug must not be empty".to_string());
    }
    if matches!(slug, "." | ".." | ".supervisor" | "self") {
        return Err(format!("board slug '{slug}' is reserved"));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid board slug '{slug}': use ASCII letters, digits, '-', or '_'"
        ));
    }
    Ok(())
}

fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "topic".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unique_topic_slug(db: &KernelDb, board_id: BoardId, title: &str) -> Result<String, String> {
    let base = slugify_title(title);
    if db
        .get_topic_by_slug(board_id, &base)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Ok(base);
    }
    for n in 2..=10_000 {
        let candidate = format!("{base}-{n}");
        if db
            .get_topic_by_slug(board_id, &candidate)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Ok(candidate);
        }
    }
    Err(format!("could not allocate a unique slug for '{title}'"))
}

fn parse_post_ref(post_ref: &str) -> Result<(&str, usize), String> {
    let Some((topic, num_str)) = post_ref.rsplit_once('#') else {
        return Err(format!(
            "invalid post ref '{post_ref}': expected '<topic>#<n>' (for example 'a1b2c3d4#2')"
        ));
    };
    if topic.is_empty() {
        return Err(format!(
            "invalid post ref '{post_ref}': missing topic before '#'"
        ));
    }
    let num: usize = num_str.parse().map_err(|_| {
        format!("invalid post number '{num_str}' in '{post_ref}': expected a positive integer")
    })?;
    if num == 0 {
        return Err(format!(
            "invalid post ref '{post_ref}': post numbers are 1-based (start at 1)"
        ));
    }
    Ok((topic, num))
}

fn parse_duration_ms(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    let Some(unit) = s.chars().next_back() else {
        return Err(format!(
            "invalid duration '{raw}': use a number followed by s, m, h, d, or w (for example '24h')"
        ));
    };
    let digits = &s[..s.len() - unit.len_utf8()];
    let value: i64 = digits.parse().map_err(|_| {
        format!(
            "invalid duration '{raw}': use a number followed by s, m, h, d, or w (for example '24h')"
        )
    })?;
    if value <= 0 {
        return Err(format!("invalid duration '{raw}': value must be positive"));
    }
    let unit_ms: i64 = match unit {
        's' => 1_000,
        'm' => 60 * 1_000,
        'h' => 3_600 * 1_000,
        'd' => 86_400 * 1_000,
        'w' => 7 * 86_400 * 1_000,
        _ => {
            return Err(format!(
                "invalid duration unit '{unit}' in '{raw}': expected s, m, h, d, or w"
            ));
        }
    };
    value
        .checked_mul(unit_ms)
        .ok_or_else(|| format!("duration '{raw}' is too large"))
}

fn backref_preview(content: &str) -> String {
    let collapsed: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(BACKREF_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn actor_board_json(handle: &str, board: &BoardRow, owner: crate::kernel_db::actor_instance::ActorInstanceId) -> serde_json::Value {
    let mut value = board_json(handle, board, None);
    value["owner_actor_id"] = owner.to_hex().into();
    value["policy"] = "owner-only".into();
    value
}

fn format_board_label(db: &KernelDb, board_id: BoardId) -> String {
    if let Ok(Some((owner, slug))) = db.actor_board_owner(board_id) {
        return format!("@actor/{}/{slug}", owner.to_hex());
    }
    let Ok(Some(board)) = db.get_board(board_id) else {
        return board_id.short();
    };
    match (board.owner_character, board.slug) {
        (Some(owner), Some(slug)) => format!("{}/{slug}", db.name_for(owner)),
        _ => format!("ctx:{}", board.board_id.short()),
    }
}

/// One `kj board list` row for `.data`.
fn board_json(handle: &str, board: &BoardRow, owner: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "handle": handle,
        "board_id": board.board_id.to_hex(),
        "policy": board.write_policy.to_string(),
        "description": board.description,
        "owner": owner,
    })
}

/// One `kj board topics|recent` row for `.data`. `board` is the board's label
/// and `path` is `<board label>/<slug>`.
fn topic_json(topic: &BoardTopicRow, board_label: &str) -> serde_json::Value {
    serde_json::json!({
        "id": topic.document_id.short(),
        "document_id": topic.document_id.to_hex(),
        "board_id": topic.board_id.to_hex(),
        "board": board_label,
        "slug": topic.slug,
        "path": format!("{board_label}/{}", topic.slug),
        "title": topic.title,
        "status": topic.status.as_str(),
        "locked": topic.locked,
        "tags": topic.tags,
        "post_count": topic.post_count,
        "last_post_at": topic.last_post_at,
        "age": super::format::format_age_compact(topic.last_post_at),
    })
}

fn format_topic_line(topic: &BoardTopicRow, board_prefix: Option<&str>) -> String {
    let age = super::format::format_age_compact(topic.last_post_at);
    let lock = if topic.locked { " [locked]" } else { "" };
    let tags = if topic.tags.is_empty() {
        String::new()
    } else {
        format!(" ({})", topic.tags.join(", "))
    };
    let name = match board_prefix {
        Some(prefix) => format!("{prefix}/{}", topic.slug),
        None => topic.slug.clone(),
    };
    format!(
        "{}  [{:<8}]  {:>3}p  {:>4}  {}{}  \"{}\"{}",
        topic.document_id.short(),
        topic.status.as_str(),
        topic.post_count,
        age,
        name,
        lock,
        topic.title,
        tags,
    )
}

#[cfg(test)]
mod tests;
