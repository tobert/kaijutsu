//! Write verbs: create, set, post, reply, edit, promote, notes.

use super::*;

impl KjDispatcher {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn board_add_note(&self, track: Option<&str>, performer: Option<&str>, at: Option<i64>, phrase_start: Option<i64>, score: Option<&str>, vi: bool, text: &str, caller: &KjCaller) -> KjResult {
        let (track, owner) = match self.notes_identity(track, performer, caller) {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj board add-note: {e}")),
        };
        let current = || self.kernel().track_timeline(&track).map(|t| t.lock().playhead().get());
        let opened = match at.or_else(current) {
            Some(tick) => tick,
            None => return KjResult::Err(format!("kj board add-note: track '{}' has no live playhead; pass --at", track.as_str())),
        };
        if vi {
            let path = format!("board://{}/music-notes/{}#new", owner.name, track.as_str());
            return match self.kernel().editor_open_board_signaled(&path, text, crate::editor::BoardEditorTarget::NewNote {
                track: track.as_str().to_string(), performer: owner.principal_id.to_hex(), opened, phrase_start, score: score.map(str::to_string),
            }, caller.clone(), Self::editor_opener_for(caller)).await {
                Ok((id, st)) => KjResult::ok_with_data(format!("opened editor session {} on {}", id.as_u64(), st.path), st.to_json(id)),
                Err(e) => KjResult::Err(format!("kj board add-note --vi: {e}")),
            };
        }
        if text.trim().is_empty() { return KjResult::Err("kj board add-note: note body must not be empty".to_string()); }
        let _notes_write = self.notes_write.lock().await;
        let sent = match current() { Some(tick) => tick, None => return KjResult::Err(format!("kj board add-note: track '{}' has no live playhead", track.as_str())) };
        let body = crate::editor::track_note_body(opened, sent, phrase_start, score, text);
        let board_ref = format!("{}/music-notes", owner.name);
        let (board_exists, topic) = {
            let db = self.kernel_db().lock();
            match db.get_character_board_by_slug(owner.principal_id, "music-notes") {
                Ok(Some(board)) => match db.get_topic_by_slug_including_archived(board.board_id, track.as_str()) {
                    Ok(topic) => (true, topic),
                    Err(e) => return KjResult::Err(format!("kj board add-note: {e}")),
                },
                Ok(None) => (false, None),
                Err(e) => return KjResult::Err(format!("kj board add-note: {e}")),
            }
        };
        if !board_exists
            && let KjResult::Err(e) = self.board_create("music-notes", Some(&owner.name), "open", "Track notes", caller)
        {
            return KjResult::Err(e);
        }
        match topic {
            Some(topic) => self.board_reply(&topic.document_id.to_hex(), None, &body, caller).await,
            None => {
                self.create_board_topic_post(&board_ref, track.as_str(), Vec::new(), &body, None, Some(track.as_str()), "post", caller).await
            },
        }
    }

    pub(super) fn board_create(
        &self,
        slug: &str,
        for_character: Option<&str>,
        policy_str: &str,
        desc: &str,
        caller: &KjCaller,
    ) -> KjResult {
        #[cfg(feature = "actor-delivery")]
        if slug.starts_with("@actor/") {
            if for_character.is_some() || policy_str != "open" {
                return KjResult::Err("kj board create: actor boards accept only their owner's writes; omit --for and --policy".into());
            }
            let db = self.kernel_db().lock();
            let (owner, name) = match self.actor_board_ref(slug, caller, &db, true) {
                Ok(pair) => pair,
                Err(e) => return KjResult::Err(format!("kj board create: {e}")),
            };
            let board = match db.create_actor_board(&caller.inv, name, desc, false) {
                Ok(board) => board,
                Err(e) => return KjResult::Err(format!("kj board create: {e}")),
            };
            let handle = format!("@actor/{}/{name}", owner.to_hex());
            return KjResult::ok_with_data(format!("created board '{handle}' [owner only]"), actor_board_json(&handle, &board, owner));
        }
        if let Err(e) = validate_board_slug(slug) {
            return KjResult::Err(format!("kj board create: {e}"));
        }
        let policy = match BoardWritePolicy::from_str(policy_str) {
            Ok(p) => p,
            Err(_) => {
                return KjResult::Err(format!(
                    "kj board create: unknown policy '{policy_str}'; expected open, curated, or locked"
                ));
            }
        };

        let db = self.kernel_db().lock();
        let owner = match for_character {
            Some(name) => match db.get_character_by_name(name) {
                Ok(Some(row)) => row,
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj board create: no character named '{name}'; run `kj character list` to see who exists"
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj board create: {e}")),
            },
            None => match self.resolve_board_caller_character(caller, "create", &db) {
                Ok(row) => row,
                Err(e) => return KjResult::Err(e),
            },
        };

        if owner.retired_at.is_some() {
            return KjResult::Err(format!(
                "kj board create: character '{}' is retired and cannot receive new boards",
                owner.name
            ));
        }

        let actor = match self.can_moderate_character(owner.principal_id, caller, &db) {
            Ok(moderator) => policy::BoardActor { moderator, ..Default::default() },
            Err(e) => return KjResult::Err(format!("kj board create: {e}")),
        };
        let target = BoardTarget { board: None, topic: None, post: None };
        if let Err(r) = policy::allows(BoardVerb::Create, &actor, &target) {
            return KjResult::Err(format!("kj board create: {r} (owner '{}')", owner.name));
        }

        let row = BoardRow {
            board_id: BoardId::new(),
            owner_character: Some(owner.principal_id),
            slug: Some(slug.to_string()),
            description: desc.to_string(),
            write_policy: policy,
            created_by: caller.inv.actor_id,
            created_at: now_millis() as i64,
            archived_at: None,
        };
        if let Err(e) = db.insert_board(&row) {
            return KjResult::Err(format!("kj board create: {e}"));
        }

        let handle = format!("{}/{slug}", owner.name);
        KjResult::ok_with_data(
            format!("created board '{handle}' [{}]", row.write_policy),
            serde_json::json!({
                "board_id": row.board_id.to_hex(),
                "handle": handle,
                "owner": owner.name,
                "slug": slug,
                "write_policy": row.write_policy.as_str(),
                "description": row.description,
            }),
        )
    }

    pub(super) fn board_set(
        &self,
        board_ref: &str,
        policy_str: Option<&str>,
        desc: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        if policy_str.is_none() && desc.is_none() {
            return KjResult::Err(
                "kj board set: pass --policy <open|curated|locked> and/or --desc '<text>'"
                    .to_string(),
            );
        }
        let policy = match policy_str {
            Some(s) => match BoardWritePolicy::from_str(s) {
                Ok(p) => Some(p),
                Err(_) => {
                    return KjResult::Err(format!(
                        "kj board set: unknown policy '{s}'; expected open, curated, or locked"
                    ));
                }
            },
            None => None,
        };

        let _change = self.board_fence().write();
        let db = self.kernel_db().lock();
        // Resolving may create a context board row; a refusal rolls it back.
        let mut refusal = None;
        let applied = db.in_transaction(|db| {
            let mut refuse = |msg: String| {
                refusal = Some(msg);
                crate::kernel_db::KernelDbError::Validation("refused".into())
            };
            let board = self
                .resolve_board_write(board_ref, caller, db)
                .map_err(|e| refuse(format!("kj board set: {e}")))?;
            self.authorize_board(BoardVerb::Set, &board, None, None, None, caller, db)
                .map_err(&mut refuse)?;
            #[cfg(feature = "actor-delivery")]
            if policy.is_some() && db.actor_board_owner(board.board_id)?.is_some() {
                return Err(refuse("kj board set: actor boards accept only their owner's writes; omit --policy".into()));
            }
            db.update_board(board.board_id, policy, desc)?;
            Ok(board)
        });
        let board = match applied {
            Ok(board) => board,
            Err(e) => return KjResult::Err(refusal.unwrap_or_else(|| format!("kj board set: {e}"))),
        };
        let updated = db
            .get_board(board.board_id)
            .ok()
            .flatten()
            .unwrap_or(board);
        let label = format_board_label(&db, updated.board_id);
        let policy = updated.write_policy.as_str();
        #[cfg(feature = "actor-delivery")]
        let policy = if label.starts_with("@actor/") { "owner-only" } else { policy };
        KjResult::ok_with_data(
            format!("updated board '{label}' [{policy}]"),
            serde_json::json!({
                "board_id": updated.board_id.to_hex(),
                "write_policy": policy,
                "description": updated.description,
            }),
        )
    }

    pub(crate) async fn board_post(
        &self,
        board_ref: &str,
        title: &str,
        tags: Vec<String>,
        text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        let title = title.trim();
        if title.is_empty() {
            return KjResult::Err("kj board post: --title must not be empty".to_string());
        }
        if text.trim().is_empty() {
            return KjResult::Err(
                "kj board post: post body must not be empty; pass body text or pipe stdin"
                    .to_string(),
            );
        }
        if text.len() > MAX_POST_BYTES {
            return KjResult::Err(format!(
                "kj board post: post body is {} bytes, exceeding the {} KiB limit ({} bytes)",
                text.len(),
                MAX_POST_BYTES / 1024,
                MAX_POST_BYTES,
            ));
        }
        self.create_board_topic_post(board_ref, title, tags, text, None, None, "post", caller)
            .await
    }

    pub(super) async fn board_promote(
        &self,
        source_ref: &str,
        to_board: &str,
        title_override: Option<&str>,
        summarize: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let (source_topic, source_board_label) = {
            let db = self.kernel_db().lock();
            let topic = match self.resolve_topic(source_ref, caller, &db) {
                Ok(t) => t,
                Err(e) => return KjResult::Err(format!("kj board promote: {e}")),
            };
            let label = format_board_label(&db, topic.board_id);
            (topic, label)
        };

        let target_title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&source_topic.title)
            .to_string();
        if let Some(raw) = title_override
            && raw.trim().is_empty()
        {
            return KjResult::Err("kj board promote: --title must not be empty".to_string());
        }

        let all_blocks = match self.block_store().non_draft_snapshots(source_topic.document_id) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj board promote: {e}")),
        };
        let visible_indexed: Vec<(usize, BlockSnapshot)> = all_blocks
            .into_iter()
            .enumerate()
            .filter(|(_, b)| !b.excluded)
            .map(|(i, b)| (i + 1, b))
            .collect();
        if visible_indexed.is_empty() {
            return KjResult::Err(format!(
                "kj board promote: source topic '{}' has no visible posts to promote",
                source_topic.slug
            ));
        }

        let provenance = format!(
            "_Promoted from `{source_board_label}/{}` ({})_\n\n",
            source_topic.slug,
            source_topic.document_id.short()
        );

        let body = if summarize {
            let Some(caller_ctx) = caller.inv.context_id else {
                return KjResult::Err(
                    "kj board promote --summarize: requires an active context with a configured `distill` slot"
                        .to_string(),
                );
            };
            let visible_blocks: Vec<BlockSnapshot> =
                visible_indexed.into_iter().map(|(_, b)| b).collect();
            let summary = match self
                .summarize_board_topic(caller_ctx, visible_blocks, &source_topic.title)
                .await
            {
                Ok(s) => s,
                Err(e) => return KjResult::Err(format!("kj board promote --summarize: {e}")),
            };
            format!("{provenance}{summary}")
        } else {
            let db = self.kernel_db().lock();
            let mut out = provenance;
            for (idx, (post_num, snap)) in visible_indexed.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let author = db.name_for(snap.author());
                out.push_str(&format!("### #{post_num} @{author}\n\n"));
                out.push_str(&snap.content);
                if !snap.content.ends_with('\n') {
                    out.push('\n');
                }
            }
            out.trim_end().to_string()
        };

        if body.len() > MAX_POST_BYTES {
            return KjResult::Err(format!(
                "kj board promote: promoted body is {} bytes, exceeding the {} KiB limit ({} bytes); pass --summarize to distill it",
                body.len(),
                MAX_POST_BYTES / 1024,
                MAX_POST_BYTES,
            ));
        }

        self.create_board_topic_post(
            to_board,
            &target_title,
            source_topic.tags,
            &body,
            Some(source_topic.document_id),
            None,
            "promote",
            caller,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn create_board_topic_post(
        &self,
        board_ref: &str,
        title: &str,
        tags: Vec<String>,
        text: &str,
        promoted_from: Option<ContextId>,
        exact_slug: Option<&str>,
        verb: &str,
        caller: &KjCaller,
    ) -> KjResult {
        let gate_config = match crate::kj::gate_policy::load_config(
            self.kernel().vfs(),
            self.kernel_db(),
        )
        .await
        {
            Ok(cfg) => cfg,
            Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
        };

        let _write = self.board_fence().read();
        let (board, slug, board_label, decision, is_root) = {
            let db = self.kernel_db().lock();
            let board = match self.resolve_board_write(board_ref, caller, &db) {
                Ok(b) => b,
                Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
            };
            let board_verb = if verb == "promote" { BoardVerb::Promote } else { BoardVerb::Post };
            let gate_key = format!("kj board {verb}");
            let gate = Some((&gate_config, &[gate_key.as_str()][..]));
            let decision = match self.authorize_board(board_verb, &board, None, None, gate, caller, &db) {
                Ok(admit) => match self.write_decision(admit, &board, caller, &db) {
                    Ok(d) => d,
                    Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
                },
                Err(e) => return KjResult::Err(e),
            };
            let slug = if let Some(slug) = exact_slug {
                match db.get_topic_by_slug_including_archived(board.board_id, slug) {
                    Ok(None) => slug.to_string(),
                    Ok(Some(_)) => return KjResult::Err(format!("kj board {verb}: topic '{slug}' already exists")),
                    Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
                }
            } else {
                match unique_topic_slug(&db, board.board_id, title) {
                    Ok(s) => s,
                    Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
                }
            };
            let label = format_board_label(&db, board.board_id);
            let is_root = match db.get_character(caller.inv.actor_id) {
                Ok(c) => c.is_some_and(|c| c.is_live_root()),
                Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
            };
            (board, slug, label, decision, is_root)
        };

        let now = now_millis() as i64;
        let should_rate_limit = match decision {
            WriteDecision::HoldForReview { .. } => !is_root,
            _ => board.write_policy == BoardWritePolicy::Open,
        };
        if should_rate_limit
            && let Err(e) = self
                .board_rate_limiter()
                .check_and_record((board.board_id, caller.inv.actor_id), now)
        {
            return KjResult::Err(format!("kj board {verb}: {}", board_rate_message(e)));
        }

        let doc_id = ContextId::new();
        let topic_row = BoardTopicRow {
            document_id: doc_id, board_id: board.board_id, slug: slug.clone(), title: title.to_string(),
            status: TopicStatus::Open, locked: false, tags, promoted_from,
            created_by: caller.inv.actor_id, created_at: now, last_post_at: now,
            post_count: if matches!(decision, WriteDecision::HoldForReview { .. }) { 0 } else { 1 },
        };
        let block_id = match decision {
            #[cfg(feature = "actor-delivery")]
            WriteDecision::PublishActor => self.block_store().create_actor_topic(&topic_row, &caller.inv, text),
            WriteDecision::PublishDirect => self.block_store().create_document_with_block(
                doc_id,
                caller.inv.actor_id,
                DocKind::Topic,
                None,
                Role::User,
                BlockKind::Text,
                text.to_string(),
                Status::Done,
                ContentType::Markdown,
            ),
            WriteDecision::HoldForReview { .. } => {
                self.block_store().create_document_with_held_block(
                    doc_id,
                    caller.inv.actor_id,
                    DocKind::Topic,
                    None,
                    Role::User,
                    BlockKind::Text,
                    text.to_string(),
                    ContentType::Markdown,
                )
            }
        };
        let block_id = match block_id {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj board {verb}: {e}")),
        };

        if !decision.records_topic() && let Err(e) = self.insert_topic_or_discard_document(&topic_row) {
            return KjResult::Err(format!("kj board {verb}: {e}"));
        }

        if let WriteDecision::HoldForReview { reviewer } = decision {
            let ask_id = match self.open_board_post_ask(
                &board,
                &board_label,
                doc_id,
                &slug,
                title,
                block_id,
                text,
                verb,
                caller,
                reviewer,
            ) {
                Ok(id) => id,
                Err(e) => {
                    // The block stays held: with no ask, nothing can publish it.
                    tracing::error!(
                        block = %block_id.to_key(),
                        "held board post has no review ask: {e}"
                    );
                    return KjResult::Err(format!(
                        "kj board {verb}: could not hold post for review: {e}; the post stays held and unpublished"
                    ));
                }
            };
            return KjResult::ok_with_data(
                format!(
                    "held {verb} on '{board_label}/{slug}' ({}) #1 for review (ask '{ask_id}'); release with `kj ledger allow '{ask_id}'`",
                    doc_id.short()
                ),
                serde_json::json!({
                    "held": true,
                    "ask_id": ask_id,
                    "document_id": doc_id.to_hex(),
                    "short_id": doc_id.short(),
                    "board_id": board.board_id.to_hex(),
                    "slug": slug,
                    "title": title,
                    "block_id": block_id.to_key(),
                    "post_number": 1,
                    "promoted_from": promoted_from.map(|id| id.to_hex()),
                }),
            );
        }

        let verb_past = if verb == "promote" { "promoted" } else { "posted" };
        KjResult::ok_with_data(
            format!(
                "{verb_past} topic '{board_label}/{slug}' ({}) #1",
                doc_id.short()
            ),
            serde_json::json!({
                "held": false,
                "document_id": doc_id.to_hex(),
                "short_id": doc_id.short(),
                "board_id": board.board_id.to_hex(),
                "slug": slug,
                "title": title,
                "block_id": block_id.to_key(),
                "post_number": 1,
                "promoted_from": promoted_from.map(|id| id.to_hex()),
            }),
        )
    }

    /// Insert the topic row for an already created topic document. When the
    /// insert fails (for example a concurrent post took the slug), delete the
    /// document so no topic document exists without a `board_topics` row.
    pub(super) fn insert_topic_or_discard_document(&self, row: &BoardTopicRow) -> Result<(), String> {
        let inserted = self.kernel_db().lock().insert_topic(row);
        let Err(e) = inserted else {
            return Ok(());
        };
        if let Err(cleanup) = self.block_store().delete_document(row.document_id) {
            tracing::error!(
                document = %row.document_id.short(),
                "orphan topic document after failed topic insert: {cleanup}"
            );
            return Err(format!("{e}; the new document {} could not be removed: {cleanup}", row.document_id.short()));
        }
        Err(e.to_string())
    }

    pub(crate) async fn board_reply(
        &self,
        topic_ref: &str,
        to: Option<usize>,
        text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        if text.trim().is_empty() {
            return KjResult::Err(
                "kj board reply: reply body must not be empty; pass body text or pipe stdin"
                    .to_string(),
            );
        }
        if text.len() > MAX_POST_BYTES {
            return KjResult::Err(format!(
                "kj board reply: reply body is {} bytes, exceeding the {} KiB limit ({} bytes)",
                text.len(),
                MAX_POST_BYTES / 1024,
                MAX_POST_BYTES,
            ));
        }

        let gate_config = match crate::kj::gate_policy::load_config(
            self.kernel().vfs(),
            self.kernel_db(),
        )
        .await
        {
            Ok(cfg) => cfg,
            Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
        };

        let _write = self.board_fence().read();
        let (board, topic, board_label, decision, is_root) = {
            let db = self.kernel_db().lock();
            let topic = match self.resolve_topic(topic_ref, caller, &db) {
                Ok(t) => t,
                Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
            };
            let board = match db.get_board(topic.board_id) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj board reply: board {} for topic '{}' no longer exists",
                        topic.board_id.short(),
                        topic.slug
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
            };
            let gate = Some((&gate_config, &["kj board reply"][..]));
            let decision = match self.authorize_board(BoardVerb::Reply, &board, Some(&topic), None, gate, caller, &db) {
                Ok(admit) => match self.write_decision(admit, &board, caller, &db) {
                    Ok(d) => d,
                    Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
                },
                Err(e) => return KjResult::Err(e),
            };
            let label = format_board_label(&db, board.board_id);
            let is_root = match db.get_character(caller.inv.actor_id) {
                Ok(c) => c.is_some_and(|c| c.is_live_root()),
                Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
            };
            (board, topic, label, decision, is_root)
        };

        let existing = match self.block_store().non_draft_snapshots(topic.document_id) {
            Ok(snaps) => snaps,
            Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
        };
        let parent_id = match to {
            Some(0) => {
                return KjResult::Err(
                    "kj board reply: --to post numbers are 1-based (start at 1)".to_string(),
                );
            }
            Some(n) => match existing.get(n - 1) {
                Some(snap) => Some(snap.id),
                None => {
                    return KjResult::Err(format!(
                        "kj board reply: post #{n} does not exist in topic '{}' (has {} posts)",
                        topic.slug,
                        existing.len()
                    ));
                }
            },
            None => None,
        };

        let now = now_millis() as i64;
        let should_rate_limit = match decision {
            WriteDecision::HoldForReview { .. } => !is_root,
            _ => board.write_policy == BoardWritePolicy::Open,
        };
        if should_rate_limit
            && let Err(e) = self
                .board_rate_limiter()
                .check_and_record((board.board_id, caller.inv.actor_id), now)
        {
            return KjResult::Err(format!("kj board reply: {}", board_rate_message(e)));
        }

        let block_id = match decision {
            #[cfg(feature = "actor-delivery")]
            WriteDecision::PublishActor => self.block_store().reply_to_actor_topic(&topic, &caller.inv, parent_id.as_ref(), text),
            WriteDecision::PublishDirect => self.block_store().insert_block_as(
                topic.document_id,
                parent_id.as_ref(),
                None,
                Role::User,
                BlockKind::Text,
                text.to_string(),
                Status::Done,
                ContentType::Markdown,
                Some(caller.inv.actor_id),
            ),
            WriteDecision::HoldForReview { .. } => self.block_store().insert_held_block_as(
                topic.document_id,
                parent_id.as_ref(),
                None,
                Role::User,
                BlockKind::Text,
                text.to_string(),
                ContentType::Markdown,
                caller.inv.actor_id,
            ),
        };
        let block_id = match block_id {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
        };

        let post_num = match self.post_number_of(topic.document_id, &block_id) {
            Ok(n) => n,
            Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
        };

        if let WriteDecision::HoldForReview { reviewer } = decision {
            let ask_id = match self.open_board_post_ask(
                &board,
                &board_label,
                topic.document_id,
                &topic.slug,
                &topic.title,
                block_id,
                text,
                "reply",
                caller,
                reviewer,
            ) {
                Ok(id) => id,
                Err(e) => {
                    // The block stays held: with no ask, nothing can publish it.
                    tracing::error!(
                        block = %block_id.to_key(),
                        "held board reply has no review ask: {e}"
                    );
                    return KjResult::Err(format!(
                        "kj board reply: could not hold reply for review: {e}; the reply stays held and unpublished"
                    ));
                }
            };
            return KjResult::ok_with_data(
                format!(
                    "held reply on '{board_label}/{}' ({}) #{post_num} for review (ask '{ask_id}'); release with `kj ledger allow '{ask_id}'`",
                    topic.slug,
                    topic.document_id.short()
                ),
                serde_json::json!({
                    "held": true,
                    "ask_id": ask_id,
                    "document_id": topic.document_id.to_hex(),
                    "short_id": topic.document_id.short(),
                    "slug": topic.slug,
                    "block_id": block_id.to_key(),
                    "post_number": post_num,
                    "parent_number": to,
                }),
            );
        }

        // The reply is already published: a failed count refresh must not
        // turn it into an error (a retry would post a duplicate). The next
        // refresh recomputes the count from the visible posts.
        if let Err(e) = refresh_topic_post_count(self.kernel(), topic.document_id, Some(now)) {
            tracing::error!(topic = %topic.document_id.short(), "reply published but {e}");
        }

        KjResult::ok_with_data(
            format!(
                "replied to '{board_label}/{}' ({}) #{post_num}",
                topic.slug,
                topic.document_id.short()
            ),
            serde_json::json!({
                "held": false,
                "document_id": topic.document_id.to_hex(),
                "short_id": topic.document_id.short(),
                "slug": topic.slug,
                "block_id": block_id.to_key(),
                "post_number": post_num,
                "parent_number": to,
            }),
        )
    }

    /// The 1-based number of `block_id` in the topic, read after its insert so
    /// concurrent replies each report their own number.
    pub(super) fn post_number_of(&self, document_id: ContextId, block_id: &BlockId) -> Result<usize, String> {
        let snaps = self.block_store().non_draft_snapshots(document_id).map_err(|e| e.to_string())?;
        snaps
            .iter()
            .position(|b| b.id == *block_id)
            .map(|i| i + 1)
            .ok_or_else(|| format!("inserted post {} is missing from topic {}", block_id.to_key(), document_id.short()))
    }

    /// Resolve a post ref and verify the caller is allowed to edit it.
    /// Returns `(board_label, topic, post_num, target_snapshot)`.
    pub(super) async fn resolve_editable_post(
        &self,
        post_ref: &str,
        caller: &KjCaller,
    ) -> Result<(String, BoardTopicRow, usize, BlockSnapshot), String> {
        let gate_config = crate::kj::gate_policy::load_config(
            self.kernel().vfs(),
            self.kernel_db(),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.resolve_editable_post_with(post_ref, &gate_config, caller)
    }

    pub(super) fn resolve_editable_post_with(
        &self,
        post_ref: &str,
        gate_config: &crate::kj::gate_policy::GateConfig,
        caller: &KjCaller,
    ) -> Result<(String, BoardTopicRow, usize, BlockSnapshot), String> {
        let (topic_part, post_num) = parse_post_ref(post_ref)?;

        let (board, topic, board_label) = {
            let db = self.kernel_db().lock();
            let topic = self.resolve_topic(topic_part, caller, &db)?;
            let board = db
                .get_board(topic.board_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("board {} not found", topic.board_id.short()))?;
            let label = format_board_label(&db, board.board_id);
            (board, topic, label)
        };

        let snaps = self
            .block_store()
            .non_draft_snapshots(topic.document_id)
            .map_err(|e| e.to_string())?;
        let target = snaps.get(post_num - 1).cloned().ok_or_else(|| {
            format!(
                "post #{post_num} does not exist in topic '{}' (has {} posts)",
                topic.slug,
                snaps.len()
            )
        })?;

        // An edit meets the hold decision of the verb that wrote the post.
        let origin_key = if post_num == 1 { "kj board post" } else { "kj board reply" };
        let gate_keys = ["kj board edit", origin_key];
        let post = PostState {
            number: post_num,
            held: target.status == Status::Pending && target.excluded,
            review: PostReview::NoAsk,
        };
        {
            let db = self.kernel_db().lock();
            self.authorize_board(
                BoardVerb::Edit,
                &board,
                Some(&topic),
                Some((target.author(), post)),
                Some((gate_config, &gate_keys[..])),
                caller,
                &db,
            )
            .map_err(|e| e.trim_start_matches("kj board edit: ").to_string())?;
        }

        Ok((board_label, topic, post_num, target))
    }

    pub(crate) async fn board_edit(
        &self,
        post_ref: &str,
        text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        if text.trim().is_empty() {
            return KjResult::Err(
                "kj board edit: replacement body must not be empty; pass body text or pipe stdin"
                    .to_string(),
            );
        }
        if text.len() > MAX_POST_BYTES {
            return KjResult::Err(format!(
                "kj board edit: replacement body is {} bytes, exceeding the {} KiB limit ({} bytes)",
                text.len(),
                MAX_POST_BYTES / 1024,
                MAX_POST_BYTES,
            ));
        }

        let gate_config = match crate::kj::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await {
            Ok(cfg) => cfg,
            Err(e) => return KjResult::Err(format!("kj board edit: {e}")),
        };
        let _write = self.board_fence().read();
        let (board_label, topic, post_num, target) =
            match self.resolve_editable_post_with(post_ref, &gate_config, caller) {
                Ok(resolved) => resolved,
                Err(e) => return KjResult::Err(format!("kj board edit: {e}")),
            };

        if let Err(e) = self.replace_post_text(&topic, &target, text, caller) {
            return KjResult::Err(format!("kj board edit: {e}"));
        }
        if let Err(e) = self
            .kernel_db()
            .lock()
            .touch_topic_last_post_at(topic.document_id, now_millis() as i64)
        {
            tracing::error!(topic = %topic.document_id.short(), "post edited but {e}");
        }

        KjResult::ok_with_data(
            format!(
                "edited post #{post_num} in '{board_label}/{}' ({})",
                topic.slug,
                topic.document_id.short()
            ),
            serde_json::json!({
                "document_id": topic.document_id.to_hex(),
                "short_id": topic.document_id.short(),
                "slug": topic.slug,
                "post_number": post_num,
                "block_id": target.id.to_key(),
            }),
        )
    }

    /// Replace the text of `target` with `text` if the post still reads as
    /// `target` does; a post that changed since the read refuses the edit.
    pub(super) fn replace_post_text(
        &self,
        topic: &BoardTopicRow,
        target: &BlockSnapshot,
        text: &str,
        caller: &KjCaller,
    ) -> Result<(), String> {
        self.block_store()
            .replace_text_checked(topic.document_id, &target.id, &target.content, text, None, Some(&caller.inv))
            .map_err(|e| e.to_string())
    }

    pub(super) fn editor_opener_for(caller: &KjCaller) -> Option<crate::editor::EditorOpener> {
        caller.inv.context_id.map(|context_id| crate::editor::EditorOpener {
            principal: caller.inv.principal_id,
            performer: caller.inv.actor_id,
            reviewer: caller.inv.reviewer_id,
            context_id,
            session_id: caller.inv.session_id,
        })
    }

    pub(super) async fn board_edit_vi(&self, post_ref: &str, caller: &KjCaller) -> KjResult {
        let (board_label, topic, post_num, target) = match self.resolve_editable_post(post_ref, caller).await {
            Ok(resolved) => resolved,
            Err(e) => return KjResult::Err(format!("kj board edit: {e}")),
        };
        let display_path = format!("board://{board_label}/{}#{post_num}", topic.slug);
        let canonical_ref = format!("{}#{post_num}", topic.document_id.short());
        let opener = Self::editor_opener_for(caller);
        match self
            .kernel()
            .editor_open_board_signaled(
                &display_path,
                &target.content,
                crate::editor::BoardEditorTarget::EditPost { post_ref: canonical_ref },
                caller.clone(),
                opener,
            )
            .await
        {
            Ok((id, st)) => KjResult::ok_with_data(
                format!("opened editor session {} on {}", id.as_u64(), st.path),
                st.to_json(id),
            ),
            Err(e) => KjResult::Err(format!("kj board edit --vi: {e}")),
        }
    }

    pub(super) async fn board_reply_vi(
        &self,
        topic_ref: &str,
        to: Option<usize>,
        initial_text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        let (board_label, topic) = {
            let db = self.kernel_db().lock();
            let topic = match self.resolve_topic(topic_ref, caller, &db) {
                Ok(t) => t,
                Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
            };
            let board = match db.get_board(topic.board_id) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj board reply: board {} not found",
                        topic.board_id.short()
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj board reply: {e}")),
            };
            if let Err(e) = self.authorize_board(BoardVerb::Reply, &board, Some(&topic), None, None, caller, &db) {
                return KjResult::Err(e);
            }
            (format_board_label(&db, board.board_id), topic)
        };

        if let Some(n) = to {
            if n == 0 {
                return KjResult::Err(
                    "kj board reply: --to post numbers are 1-based (start at 1)".to_string(),
                );
            }
            let count = self
                .block_store()
                .non_draft_snapshots(topic.document_id)
                .map(|s| s.len())
                .unwrap_or(0);
            if n > count {
                return KjResult::Err(format!(
                    "kj board reply: post #{n} does not exist in topic '{}' (has {count} posts)",
                    topic.slug
                ));
            }
        }

        let display_path = match to {
            Some(n) => format!("board://{board_label}/{}#re-{n}", topic.slug),
            None => format!("board://{board_label}/{}#new", topic.slug),
        };
        let opener = Self::editor_opener_for(caller);
        match self
            .kernel()
            .editor_open_board_signaled(
                &display_path,
                initial_text,
                crate::editor::BoardEditorTarget::NewReply {
                    topic_ref: topic.document_id.short(),
                    to,
                },
                caller.clone(),
                opener,
            )
            .await
        {
            Ok((id, st)) => KjResult::ok_with_data(
                format!("opened editor session {} on {}", id.as_u64(), st.path),
                st.to_json(id),
            ),
            Err(e) => KjResult::Err(format!("kj board reply --vi: {e}")),
        }
    }

    pub(super) async fn board_post_vi(
        &self,
        board_ref: &str,
        title: &str,
        tags: Vec<String>,
        initial_text: &str,
        caller: &KjCaller,
    ) -> KjResult {
        let title = title.trim();
        if title.is_empty() {
            return KjResult::Err("kj board post: --title must not be empty".to_string());
        }
        let board_label = {
            let db = self.kernel_db().lock();
            let board = match self.resolve_board_read(board_ref, caller, &db) {
                Ok(ReadBoard::Found(b)) => {
                    if let Err(e) = self.authorize_board(BoardVerb::Post, &b, None, None, None, caller, &db) {
                        return KjResult::Err(e);
                    }
                    Some(b)
                }
                Ok(ReadBoard::Uncreated) => None,
                Err(e) => return KjResult::Err(format!("kj board post: {e}")),
            };
            board
                .map(|b| format_board_label(&db, b.board_id))
                .unwrap_or_else(|| board_ref.to_string())
        };
        let slug_preview = slugify_title(title);
        let display_path = format!("board://{board_label}/{slug_preview}#1");
        let opener = Self::editor_opener_for(caller);
        match self
            .kernel()
            .editor_open_board_signaled(
                &display_path,
                initial_text,
                crate::editor::BoardEditorTarget::NewTopic {
                    board_ref: board_ref.to_string(),
                    title: title.to_string(),
                    tags,
                },
                caller.clone(),
                opener,
            )
            .await
        {
            Ok((id, st)) => KjResult::ok_with_data(
                format!("opened editor session {} on {}", id.as_u64(), st.path),
                st.to_json(id),
            ),
            Err(e) => KjResult::Err(format!("kj board post --vi: {e}")),
        }
    }
}
