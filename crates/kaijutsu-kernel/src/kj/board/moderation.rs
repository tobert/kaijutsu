//! Moderation verbs: topic status and lock, post hide and unhide.

use super::*;

impl KjDispatcher {
    pub(super) fn board_set_topic_status(
        &self,
        topic_ref: &str,
        new_status: TopicStatus,
        verb: BoardVerb,
        caller: &KjCaller,
    ) -> KjResult {
        let verb_str = verb.as_str();
        let _change = self.board_fence().write();
        let db = self.kernel_db().lock();
        let include_archived = verb == BoardVerb::Reopen;
        let topic = match self.resolve_topic_with_archived(topic_ref, include_archived, caller, &db) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
        };
        let board = match self.topic_board(&topic, verb, &db) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(e),
        };
        if let Err(e) = self.authorize_board(verb, &board, Some(&topic), None, None, caller, &db) {
            return KjResult::Err(e);
        }

        if let Err(e) = db.set_topic_status(topic.document_id, new_status) {
            return KjResult::Err(format!("kj board {verb_str}: {e}"));
        }

        let message = if verb == BoardVerb::Unpin {
            format!("unpinned topic '{}' ({})", topic.slug, topic.document_id.short())
        } else {
            format!(
                "topic '{}' ({}) is now {}",
                topic.slug,
                topic.document_id.short(),
                new_status
            )
        };
        KjResult::ok_with_data(
            message,
            serde_json::json!({
                "document_id": topic.document_id.to_hex(),
                "slug": topic.slug,
                "status": new_status.as_str(),
            }),
        )
    }

    pub(super) fn board_set_topic_locked(&self, topic_ref: &str, locked: bool, caller: &KjCaller) -> KjResult {
        let verb = if locked { BoardVerb::Lock } else { BoardVerb::Unlock };
        let verb_str = verb.as_str();
        let _change = self.board_fence().write();
        let db = self.kernel_db().lock();
        let topic = match self.resolve_topic(topic_ref, caller, &db) {
            Ok(t) => t,
            Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
        };
        let board = match self.topic_board(&topic, verb, &db) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(e),
        };
        if let Err(e) = self.authorize_board(verb, &board, Some(&topic), None, None, caller, &db) {
            return KjResult::Err(e);
        }
        if let Err(e) = db.set_topic_locked(topic.document_id, locked) {
            return KjResult::Err(format!("kj board {verb_str}: {e}"));
        }
        let state = if locked { "locked" } else { "unlocked" };
        KjResult::ok_with_data(
            format!("{state} topic '{}' ({})", topic.slug, topic.document_id.short()),
            serde_json::json!({
                "document_id": topic.document_id.to_hex(),
                "slug": topic.slug,
                "locked": locked,
            }),
        )
    }

    pub(super) fn board_set_post_hidden(&self, post_ref: &str, hidden: bool, caller: &KjCaller) -> KjResult {
        let verb = if hidden { BoardVerb::Hide } else { BoardVerb::Unhide };
        let verb_str = verb.as_str();
        let (topic_part, post_num) = match parse_post_ref(post_ref) {
            Ok(pair) => pair,
            Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
        };

        let _write = self.board_fence().read();
        let (board, topic) = {
            let db = self.kernel_db().lock();
            let topic = match self.resolve_topic(topic_part, caller, &db) {
                Ok(t) => t,
                Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
            };
            match self.topic_board(&topic, verb, &db) {
                Ok(b) => (b, topic),
                Err(e) => return KjResult::Err(e),
            }
        };

        let snaps = match self.block_store().non_draft_snapshots(topic.document_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
        };
        let Some(target) = snaps.get(post_num - 1) else {
            return KjResult::Err(format!(
                "kj board {verb_str}: post #{post_num} does not exist in topic '{}' (has {} posts)",
                topic.slug,
                snaps.len()
            ));
        };

        {
            let db = self.kernel_db().lock();
            let review = match db.approval_for_board_post(&target.id) {
                Ok(None) => PostReview::NoAsk,
                Ok(Some(id)) => match db.get_approval(&id) {
                    Ok(Some(row)) => PostReview::Ask { id, status: row.status },
                    Ok(None) => PostReview::MissingRecord { id },
                    Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
                },
                Err(e) => return KjResult::Err(format!("kj board {verb_str}: {e}")),
            };
            let post = PostState {
                number: post_num,
                held: target.status == Status::Pending && target.excluded,
                review,
            };
            if let Err(e) =
                self.authorize_board(verb, &board, Some(&topic), Some((target.author(), post)), None, caller, &db)
            {
                return KjResult::Err(e);
            }
        }

        if let Err(e) = self.block_store().set_excluded_checked(topic.document_id, &target.id, hidden, Some(&caller.inv), None) {
            return KjResult::Err(format!("kj board {verb_str}: {e}"));
        }
        if let Err(e) = refresh_topic_post_count(self.kernel(), topic.document_id, None) {
            tracing::error!(topic = %topic.document_id.short(), "{verb_str} applied but {e}");
        }

        let state = if hidden { "hid" } else { "restored" };
        KjResult::ok_with_data(
            format!("{state} post #{post_num} in topic '{}' ({})", topic.slug, topic.document_id.short()),
            serde_json::json!({
                "document_id": topic.document_id.to_hex(),
                "post_number": post_num,
                "block_id": target.id.to_key(),
                "excluded": hidden,
            }),
        )
    }
}
