//! Board authorization: one predicate decides every `kj board` write.
//!
//! A verb gathers facts about the caller and its target, then asks
//! [`allows`]. Nothing is allowed unless a rule below admits it. The rules
//! are the ones `docs/board.md` states under "Moderation, curation, and gate
//! policy" and "Topic states":
//!
//! - An archived board is read-only for everyone.
//! - A `locked` board is read-only except for root or `house`; a moderator
//!   may still `unlock` a topic.
//! - An archived topic accepts only `reopen`, and only from a moderator.
//! - Moderation verbs (`set`, `archive`, `pin`, `unpin`, `lock`, `unlock`,
//!   `hide`, `unhide`) need a moderator: the board owner, its supervisor chain,
//!   root, `house`, or `operator`.
//! - `resolve` and `reopen` accept the topic creator or a moderator, and
//!   refuse a pinned topic so a pin is dropped only by `unpin`; `archive`
//!   refuses a pinned topic the same way.
//! - `post`, `promote`, `reply`, and `edit` are admitted directly or held
//!   for review by the board's write policy and the caller's `gate.toml`
//!   verdict. An edit cannot be held, so an edit that would be held is
//!   refused.

use std::fmt;

use kaijutsu_types::{BoardWritePolicy, PrincipalId, TopicStatus};

use super::{BoardRow, BoardTopicRow, KjCaller, KjDispatcher, KernelDb};
use crate::kj::gate_policy::{ConfigTierOverride, GateConfig};

/// A `kj board` write verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BoardVerb {
    Create,
    Set,
    Post,
    Promote,
    Reply,
    Edit,
    Resolve,
    Reopen,
    Archive,
    Pin,
    Unpin,
    Lock,
    Unlock,
    Hide,
    Unhide,
}

impl BoardVerb {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Set => "set",
            Self::Post => "post",
            Self::Promote => "promote",
            Self::Reply => "reply",
            Self::Edit => "edit",
            Self::Resolve => "resolve",
            Self::Reopen => "reopen",
            Self::Archive => "archive",
            Self::Pin => "pin",
            Self::Unpin => "unpin",
            Self::Lock => "lock",
            Self::Unlock => "unlock",
            Self::Hide => "hide",
            Self::Unhide => "unhide",
        }
    }
}

/// What the caller is relative to one target.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BoardActor {
    /// A live root character, or holding `house`.
    pub root_or_house: bool,
    /// Board owner, on its supervisor chain, root, `house`, or `operator`. For
    /// `create`, the same relation to the owning character.
    pub moderator: bool,
    /// Created the target topic.
    pub topic_creator: bool,
    /// Authored the target post.
    pub post_author: bool,
    /// The caller's `gate.toml` verdict for this verb, if one applies.
    pub gate: Option<ConfigTierOverride>,
}

/// The board a verb acts on.
pub(super) struct BoardState<'a> {
    pub label: &'a str,
    pub policy: BoardWritePolicy,
    pub archived: bool,
}

/// The topic a verb acts on.
pub(super) struct TopicState<'a> {
    pub slug: &'a str,
    pub short: String,
    pub status: TopicStatus,
    pub locked: bool,
}

/// The review record of the post a verb acts on.
pub(super) enum PostReview {
    /// No review ask is bound to the post.
    NoAsk,
    /// A bound ask in this status.
    Ask { id: String, status: crate::ApprovalStatus },
    /// A bound ask whose approval record is missing.
    MissingRecord { id: String },
}

/// The post a verb acts on.
pub(super) struct PostState {
    pub number: usize,
    /// `Status::Pending` and excluded: held for review.
    pub held: bool,
    pub review: PostReview,
}

/// Everything a verb acts on. `board` is `None` only for `create`.
pub(super) struct BoardTarget<'a> {
    pub board: Option<BoardState<'a>>,
    pub topic: Option<TopicState<'a>>,
    pub post: Option<PostState>,
}

/// How an allowed write lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Admit {
    /// The write takes effect now.
    Direct,
    /// The write lands held and opens a review ask.
    Hold,
}

/// Why a verb was refused. Displays without the `kj board <verb>:` prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal(pub String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const MODERATOR: &str = "board owner, supervisor, root, house, or operator";

fn refuse<T>(msg: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(msg.into()))
}

/// Decide whether `actor` may perform `verb` on `target`.
pub(super) fn allows(
    verb: BoardVerb,
    actor: &BoardActor,
    target: &BoardTarget<'_>,
) -> Result<Admit, Refusal> {
    let verb_str = verb.as_str();
    let Some(board) = &target.board else {
        return match verb {
            BoardVerb::Create if actor.moderator => Ok(Admit::Direct),
            BoardVerb::Create => {
                refuse("creating a board for another character requires supervisor, house, or operator authority")
            }
            _ => refuse(format!("{verb_str} needs a board")),
        };
    };
    if verb == BoardVerb::Create {
        return refuse("create takes an owner, not an existing board");
    }
    if board.archived {
        return refuse(format!("board '{}' is archived and read-only", board.label));
    }
    if board.policy == BoardWritePolicy::Locked && !actor.root_or_house {
        if verb == BoardVerb::Unlock {
            if !actor.moderator {
                return refuse(format!(
                    "board '{}' is locked; only root, house, or a moderator can unlock on it",
                    board.label
                ));
            }
        } else {
            return refuse(format!(
                "board '{}' is locked; only root or house can {verb_str} on it",
                board.label
            ));
        }
    }

    if let Some(topic) = &target.topic
        && topic.status == TopicStatus::Archived
    {
        return match verb {
            BoardVerb::Reopen if actor.moderator => Ok(Admit::Direct),
            BoardVerb::Reopen => refuse(format!(
                "topic '{}' is archived; only the {MODERATOR} can restore it",
                topic.slug
            )),
            _ => refuse(format!(
                "topic '{}' is archived; a moderator restores it with `kj board reopen '{}'`",
                topic.slug, topic.short
            )),
        };
    }

    let require_moderator = || -> Result<Admit, Refusal> {
        if actor.moderator {
            Ok(Admit::Direct)
        } else {
            refuse(format!("{verb_str} requires {MODERATOR} authority"))
        }
    };

    match verb {
        BoardVerb::Create => unreachable!("create returned above"),
        BoardVerb::Archive => {
            require_moderator()?;
            let topic = target.topic.as_ref().expect("archive targets a topic");
            if topic.status == TopicStatus::Pinned {
                return refuse(format!(
                    "topic '{}' is pinned; unpin it first with `kj board unpin '{}'`",
                    topic.slug, topic.short
                ));
            }
            Ok(Admit::Direct)
        }
        BoardVerb::Set
        | BoardVerb::Pin
        | BoardVerb::Lock
        | BoardVerb::Unlock
        | BoardVerb::Hide => require_moderator(),
        BoardVerb::Unpin => {
            require_moderator()?;
            let topic = target.topic.as_ref().expect("unpin targets a topic");
            if topic.status != TopicStatus::Pinned {
                return refuse(format!("topic '{}' is {}, not pinned", topic.slug, topic.status));
            }
            Ok(Admit::Direct)
        }
        BoardVerb::Unhide => {
            require_moderator()?;
            let topic = target.topic.as_ref().expect("unhide targets a topic");
            let post = target.post.as_ref().expect("unhide targets a post");
            unhide_review(topic.slug, post)
        }
        BoardVerb::Resolve | BoardVerb::Reopen => {
            if !actor.topic_creator && !actor.moderator {
                return refuse(format!("{verb_str} requires the topic creator or {MODERATOR} authority"));
            }
            let topic = target.topic.as_ref().expect("resolve and reopen target a topic");
            if topic.status == TopicStatus::Pinned {
                return refuse(format!(
                    "topic '{}' is pinned; unpin it first with `kj board unpin '{}'`",
                    topic.slug, topic.short
                ));
            }
            Ok(Admit::Direct)
        }
        BoardVerb::Post | BoardVerb::Promote => Ok(write_admission(board.policy, actor)),
        BoardVerb::Reply => {
            let topic = target.topic.as_ref().expect("reply targets a topic");
            if topic.locked {
                return refuse(format!(
                    "topic '{}' is locked and accepts no new replies",
                    topic.slug
                ));
            }
            Ok(write_admission(board.policy, actor))
        }
        BoardVerb::Edit => {
            let topic = target.topic.as_ref().expect("edit targets a topic");
            let post = target.post.as_ref().expect("edit targets a post");
            if topic.locked {
                return refuse(format!(
                    "topic '{}' is locked; unlock it first with `kj board unlock '{}'`",
                    topic.slug, topic.short
                ));
            }
            if post.held {
                return refuse(format!(
                    "post #{} in topic '{}' is held pending review and cannot be edited",
                    post.number, topic.slug
                ));
            }
            if !actor.post_author && !actor.moderator {
                return refuse(format!(
                    "editing another author's post on board '{}' requires {MODERATOR} authority",
                    board.label
                ));
            }
            match write_admission(board.policy, actor) {
                Admit::Direct => Ok(Admit::Direct),
                Admit::Hold => refuse(format!(
                    "an edit of post #{} on board '{}' would be held for review, and edits cannot be held; reply instead",
                    post.number, board.label
                )),
            }
        }
    }
}

/// The hold decision for a write that passed the board checks.
fn write_admission(policy: BoardWritePolicy, actor: &BoardActor) -> Admit {
    match policy {
        BoardWritePolicy::Locked => Admit::Direct,
        BoardWritePolicy::Open => match actor.gate {
            Some(ConfigTierOverride::Deny | ConfigTierOverride::Ask) => Admit::Hold,
            _ => Admit::Direct,
        },
        BoardWritePolicy::Curated => {
            if actor.moderator || actor.gate == Some(ConfigTierOverride::Allow) {
                Admit::Direct
            } else {
                Admit::Hold
            }
        }
    }
}

/// `unhide` publishes a post, so a post bound to a review ask publishes only
/// after that ask allowed it, and a held post with no ask never does.
fn unhide_review(slug: &str, post: &PostState) -> Result<Admit, Refusal> {
    let n = post.number;
    match &post.review {
        PostReview::Ask { status, .. } if status.is_allowed() => Ok(Admit::Direct),
        PostReview::Ask { id, status: s @ (crate::ApprovalStatus::Pending | crate::ApprovalStatus::Claimed) } => {
            refuse(format!(
                "post #{n} in topic '{slug}' is held pending review (ask '{id}', status {s}); release it with `kj ledger allow '{id}'`"
            ))
        }
        PostReview::Ask { id, status } => refuse(format!(
            "post #{n} in topic '{slug}' cannot be unhidden because review ask '{id}' is {status}"
        )),
        PostReview::MissingRecord { id } => refuse(format!(
            "post #{n} in topic '{slug}' is bound to review ask '{id}' whose approval record is missing"
        )),
        PostReview::NoAsk if post.held => refuse(format!(
            "post #{n} in topic '{slug}' is held for review with no review ask, so nothing can publish it"
        )),
        PostReview::NoAsk => Ok(Admit::Direct),
    }
}

impl KjDispatcher {
    /// True if caller is a live root character or holds the `house`
    /// capability. The rc lifecycle's `privileged` flag governs binding
    /// writes only; it confers no board authority.
    pub(super) fn caller_is_root_or_house(&self, caller: &KjCaller, db: &KernelDb) -> Result<bool, String> {
        if db
            .get_character(caller.inv.actor_id)
            .map_err(|e| e.to_string())?
            .is_some_and(|c| c.is_live_root())
        {
            return Ok(true);
        }
        let Some(ctx) = caller.inv.context_id else {
            return Ok(false);
        };
        db.get_context_binding(ctx)
            .map(|b| b.is_some_and(|b| b.allows(&crate::mcp::Capability::House)))
            .map_err(|e| e.to_string())
    }

    /// True if caller is root, `house`, or holds the `operator` capability.
    fn caller_is_root_house_or_operator(&self, caller: &KjCaller, db: &KernelDb) -> Result<bool, String> {
        if self.caller_is_root_or_house(caller, db)? {
            return Ok(true);
        }
        let Some(ctx) = caller.inv.context_id else {
            return Ok(false);
        };
        db.get_context_binding(ctx)
            .map(|b| b.is_some_and(|b| b.allows(&crate::mcp::Capability::Operator)))
            .map_err(|e| e.to_string())
    }

    /// True if caller can moderate a character (is that character, on its
    /// supervisor chain, or root/`house`/`operator`).
    pub(super) fn can_moderate_character(
        &self,
        target_character: PrincipalId,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<bool, String> {
        if caller.inv.actor_id == target_character {
            return Ok(true);
        }
        if self.caller_is_root_house_or_operator(caller, db)? {
            return Ok(true);
        }
        db.is_on_supervisor_chain_of_character(caller.inv.actor_id, caller.inv.context_id, target_character)
            .map_err(|e| e.to_string())
    }

    /// True if caller is board owner, on owner's supervisor chain, or
    /// root/`house`/`operator`.
    fn can_moderate_board(&self, board: &BoardRow, caller: &KjCaller, db: &KernelDb) -> Result<bool, String> {
        if let Some(owner_char) = board.owner_character {
            return self.can_moderate_character(owner_char, caller, db);
        }
        if self.caller_is_root_house_or_operator(caller, db)? {
            return Ok(true);
        }
        let owners = db.contexts_for_board(board.board_id).map_err(|e| e.to_string())?;
        for ctx in &owners {
            if caller.inv.context_id == Some(ctx.context_id) || ctx.performer == Some(caller.inv.actor_id) {
                return Ok(true);
            }
            if db
                .is_on_supervisor_chain_of_context(caller.inv.actor_id, caller.inv.context_id, ctx.context_id)
                .map_err(|e| e.to_string())?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Gather the caller's facts relative to `board`, `topic`, and the author
    /// of the target post. `gate_keys` are the `gate.toml` keys consulted for
    /// the write's hold decision, most specific first; pass none for a verb
    /// the gate does not hold.
    pub(super) fn board_actor(
        &self,
        board: &BoardRow,
        topic: Option<&BoardTopicRow>,
        post_author: Option<PrincipalId>,
        gate: Option<(&GateConfig, &[&str])>,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<BoardActor, String> {
        let gate = match gate {
            Some((config, keys)) => {
                let performer = crate::kj::gate_policy::performer_for_actor(db, caller.inv.actor_id)?;
                let mut candidates: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();
                candidates.push("kj board".to_string());
                config.performer_override(performer.as_ref(), &candidates)
            }
            None => None,
        };
        #[cfg(feature = "actor-delivery")]
        if db.require_actor_board_writer(board.board_id, &caller.inv).map_err(|e| e.to_string())?.is_some() {
            // A character-level review cannot stand in for the writing actor.
            if matches!(gate, Some(ConfigTierOverride::Deny | ConfigTierOverride::Ask)) {
                return Err("the gate does not allow this actor board write without review".into());
            }
            return Ok(BoardActor { moderator: true, gate, ..Default::default() });
        }
        Ok(BoardActor {
            root_or_house: self.caller_is_root_or_house(caller, db)?,
            moderator: self.can_moderate_board(board, caller, db)?,
            topic_creator: topic.is_some_and(|t| t.created_by == caller.inv.actor_id),
            post_author: post_author == Some(caller.inv.actor_id),
            gate,
        })
    }

    /// Gather facts for `verb` on `board` (and `topic`, and the target post
    /// with its author), then ask [`allows`]. A refusal comes back as the
    /// `kj board <verb>:` error text.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn authorize_board(
        &self,
        verb: BoardVerb,
        board: &BoardRow,
        topic: Option<&BoardTopicRow>,
        post: Option<(PrincipalId, PostState)>,
        gate: Option<(&GateConfig, &[&str])>,
        caller: &KjCaller,
        db: &KernelDb,
    ) -> Result<Admit, String> {
        let verb_str = verb.as_str();
        let (author, post) = match post {
            Some((author, post)) => (Some(author), Some(post)),
            None => (None, None),
        };
        let actor = self
            .board_actor(board, topic, author, gate, caller, db)
            .map_err(|e| format!("kj board {verb_str}: {e}"))?;
        let label = super::format_board_label(db, board.board_id);
        let target = BoardTarget {
            board: Some(board_state(board, &label)),
            topic: topic.map(topic_state),
            post,
        };
        allows(verb, &actor, &target).map_err(|r| format!("kj board {verb_str}: {r}"))
    }
}

/// The board facts [`allows`] reads.
pub(super) fn board_state<'a>(board: &BoardRow, label: &'a str) -> BoardState<'a> {
    BoardState { label, policy: board.write_policy, archived: board.archived_at.is_some() }
}

/// The topic facts [`allows`] reads.
pub(super) fn topic_state(topic: &BoardTopicRow) -> TopicState<'_> {
    TopicState {
        slug: &topic.slug,
        short: topic.document_id.short(),
        status: topic.status,
        locked: topic.locked,
    }
}
