//! Read verbs: list, topics, read, recent, notes, search.

use super::*;

impl KjDispatcher {
    pub(super) fn notes_identity(&self, track: Option<&str>, performer: Option<&str>, caller: &KjCaller) -> Result<(kaijutsu_types::TrackId, CharacterRow), String> {
        let track = self.resolve_track_for_ctx(track, caller.require_context().map_err(|e| e.message().to_string())?)?;
        let db = self.kernel_db().lock();
        let owner = match performer {
            Some(value) => {
                let row = if let Ok(id) = PrincipalId::parse(value) {
                    db.get_character(id)
                } else {
                    db.get_character_by_name(value)
                }.map_err(|e| e.to_string())?;
                row.ok_or_else(|| format!("no character '{value}'"))?
            }
            None => db.get_character(caller.inv.actor_id).map_err(|e| e.to_string())?
                .ok_or_else(|| "caller has no character".to_string())?,
        };
        Ok((track, owner))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn board_notes(&self, topic_ref: Option<&str>, track: Option<&str>, performer: Option<&str>, after: Option<usize>, before: Option<usize>, limit: Option<usize>, json: bool, caller: &KjCaller) -> KjResult {
        let topic = if let Some(topic_ref) = topic_ref {
            let db = self.kernel_db().lock();
            match self.resolve_topic_with_archived(topic_ref, true, caller, &db) {
                Ok(topic) => Some(topic),
                Err(e) => return KjResult::Err(format!("kj board notes: {e}")),
            }
        } else {
            let (track, owner) = match self.notes_identity(track, performer, caller) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj board notes: {e}")),
            };
            let db = self.kernel_db().lock();
            match db.get_character_board_by_slug(owner.principal_id, "music-notes") {
                Ok(Some(board)) => match db.get_topic_by_slug_including_archived(board.board_id, track.as_str()) {
                    Ok(topic) => topic,
                    Err(e) => return KjResult::Err(format!("kj board notes: {e}")),
                },
                Ok(None) => None,
                Err(e) => return KjResult::Err(format!("kj board notes: {e}")),
            }
        };
        let mut posts = Vec::new();
        if let Some(topic) = &topic && limit != Some(0) {
            let blocks = match self.block_store().non_draft_snapshots(topic.document_id) {
                Ok(blocks) => blocks,
                Err(e) => return KjResult::Err(format!("kj board notes: {e}")),
            };
            let selected = blocks.iter().enumerate().filter(|(index, block)| {
                let number = index + 1;
                !block.excluded && !after.is_some_and(|n| number <= n) && !before.is_some_and(|n| number >= n)
            });
            let max = limit.unwrap_or(if after.is_some() { usize::MAX } else { 4 });
            let selected: Vec<_> = if after.is_some() {
                selected.take(max).collect()
            } else {
                selected.rev().take(max).collect()
            };
            for (index, block) in selected {
                posts.push(serde_json::json!({"number": index + 1, "block_id": block.id.to_key(), "body": block.content, "author_id": block.author().to_hex(), "created_at": block.created_at}));
            }
        }
        let data = serde_json::json!({"topic_id": topic.map(|t| t.document_id.to_hex()), "posts": posts});
        let message = if json { data.to_string() } else {
            data["posts"].as_array().unwrap().iter().map(|p| format!("#{}\n{}", p["number"], p["body"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n\n")
        };
        KjResult::ok_with_data(message, data)
    }

    pub(super) fn board_list(&self, character: Option<&str>, all: bool, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();

        let mut lines = Vec::new();
        let mut handles = Vec::new();

        if character.is_none()
            && let Some(ctx_id) = caller.inv.context_id
            && let Ok(Some(ctx)) = db.get_context(ctx_id)
            && let Some(bid) = ctx.board_id
            && let Ok(Some(board)) = db.get_board(bid)
            && board.archived_at.is_none()
        {
            let desc = if board.description.is_empty() {
                "(context board)"
            } else {
                board.description.as_str()
            };
            lines.push(format!(".  [{}]  {desc}", board.write_policy));
            handles.push(board_json(".", &board, None));
        }

        if character.is_none() {
            let current = if all { None } else {
                caller.inv.context_id.and_then(|ctx| db.actor_instance(ctx).ok().flatten()).map(|actor| actor.id)
            };
            if all || current.is_some() {
                let boards = match db.actor_boards(current) {
                    Ok(rows) => rows,
                    Err(e) => return KjResult::Err(format!("kj board list: {e}")),
                };
                for (owner, slug, board) in boards {
                    if board.archived_at.is_some() { continue; }
                    let handle = format!("@actor/{}/{slug}", owner.to_hex());
                    lines.push(format!("{handle}  [owner only]  {}", board.description));
                    handles.push(actor_board_json(&handle, &board, owner));
                }
            }
        }

        if all {
            let boards = match db.list_all_character_boards(false) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj board list: {e}")),
            };
            for (char_name, board) in boards {
                let slug = board.slug.as_deref().unwrap_or("-");
                let handle = format!("{char_name}/{slug}");
                if board.description.is_empty() {
                    lines.push(format!("{handle}  [{}]", board.write_policy));
                } else {
                    lines.push(format!("{handle}  [{}]  {}", board.write_policy, board.description));
                }
                handles.push(board_json(&handle, &board, Some(&char_name)));
            }
            if lines.is_empty() {
                return KjResult::ok_with_data("(no boards)", serde_json::Value::Array(handles));
            }
            return KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(handles));
        }

        let target_char = match character {
            Some(name) => match db.get_character_by_name(name) {
                Ok(Some(row)) => Some(row),
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj board list: no character named '{name}'; run `kj character list` to see who exists"
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj board list: {e}")),
            },
            None => match db.get_character(caller.inv.actor_id) {
                Ok(row) => row,
                Err(e) => return KjResult::Err(format!("kj board list: {e}")),
            },
        };

        if let Some(ref ch) = target_char {
            let boards = match db.list_character_boards(ch.principal_id, false) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj board list: {e}")),
            };
            for board in boards {
                let slug = board.slug.as_deref().unwrap_or("-");
                let handle = format!("{}/{slug}", ch.name);
                if board.description.is_empty() {
                    lines.push(format!("{handle}  [{}]", board.write_policy));
                } else {
                    lines.push(format!("{handle}  [{}]  {}", board.write_policy, board.description));
                }
                handles.push(board_json(&handle, &board, Some(&ch.name)));
            }
        } else if lines.is_empty() {
            return KjResult::Err(format!(
                "kj board list: principal {} has no character; pass `--all`, pass a character name, or run `kj character create '<name>'`",
                caller.inv.actor_id.short()
            ));
        }

        if lines.is_empty() {
            let hint = match target_char {
                Some(ch) => format!(
                    "(no boards owned by {}; try `kj board list --all` or `kj board recent`)",
                    ch.name
                ),
                None => "(no boards; try `kj board list --all` or `kj board recent`)".to_string(),
            };
            return KjResult::ok_with_data(hint, serde_json::Value::Array(handles));
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(handles))
    }

    pub(super) fn board_topics(
        &self,
        board_ref: &str,
        status: Option<&str>,
        tag: Option<&str>,
        limit: usize,
        include_hidden: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let mut topics = {
            let db = self.kernel_db().lock();
            let board = match self.resolve_board_read(board_ref, caller, &db) {
                Ok(ReadBoard::Found(b)) => b,
                Ok(ReadBoard::Uncreated) => {
                    return KjResult::ok_with_data("(no topics)", serde_json::Value::Array(Vec::new()));
                }
                Err(e) => return KjResult::Err(format!("kj board topics: {e}")),
            };

            let (status_filter, exclude_archived) = match status {
                None => (None, true),
                Some("all") => (None, false),
                Some(s) => match TopicStatus::from_str(s) {
                    Ok(st) => (Some(st), false),
                    Err(_) => return KjResult::Err(format!("kj board topics: unknown status '{s}'")),
                },
            };

            let query_limit = if exclude_archived || !include_hidden {
                None
            } else {
                Some(limit)
            };
            let mut rows = match db.list_topics(board.board_id, status_filter, tag, query_limit) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj board topics: {e}")),
            };
            if exclude_archived {
                rows.retain(|t| t.status != TopicStatus::Archived);
            }
            rows
        };

        if !include_hidden {
            topics.retain(|t| self.topic_has_visible_posts(t.document_id));
        }
        topics.truncate(limit);

        if topics.is_empty() {
            return KjResult::ok_with_data("(no topics)", serde_json::Value::Array(Vec::new()));
        }

        let lines: Vec<String> = topics
            .iter()
            .map(|t| format_topic_line(t, None))
            .collect();
        let db = self.kernel_db().lock();
        let mut board_labels: HashMap<BoardId, String> = HashMap::new();
        let rows: Vec<serde_json::Value> = topics
            .iter()
            .map(|t| {
                let label = board_labels
                    .entry(t.board_id)
                    .or_insert_with(|| format_board_label(&db, t.board_id));
                topic_json(t, label)
            })
            .collect();
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(rows))
    }

    pub(in crate::kj) fn board_read(
        &self,
        topic_ref: &str,
        mut posts: ReadPosts,
        include_hidden: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let topic = {
            let db = self.kernel_db().lock();
            match self.resolve_topic_with_archived(topic_ref, true, caller, &db) {
                Ok(t) => t,
                Err(e) => return KjResult::Err(format!("kj board read: {e}")),
            }
        };

        let blocks = match self.block_store().non_draft_snapshots(topic.document_id) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj board read: {e}")),
        };

        let db = self.kernel_db().lock();

        // Build 1-based post index across all blocks so hiding a post never
        // renumbers later posts and backrefs always resolve to stable numbers.
        struct IndexedPost<'a> {
            number: usize,
            author: String,
            snap: &'a BlockSnapshot,
        }
        let indexed: Vec<IndexedPost<'_>> = blocks
            .iter()
            .enumerate()
            .map(|(i, snap)| IndexedPost {
                number: i + 1,
                author: db.name_for(snap.author()),
                snap,
            })
            .collect();
        let by_id: HashMap<BlockId, &IndexedPost<'_>> =
            indexed.iter().map(|p| (p.snap.id, p)).collect();

        let visible = |p: &&IndexedPost<'_>| include_hidden || !p.snap.excluded;
        let selected: Vec<_> = match &mut posts {
            ReadPosts::After(n) | ReadPosts::Since(n) => indexed.iter().skip(*n).filter(visible).collect(),
            ReadPosts::Seqs(numbers) => {
                numbers.sort_unstable();
                numbers.dedup();
                numbers.iter().filter_map(|n| indexed.get(n.get() - 1)).filter(visible).collect()
            }
            ReadPosts::Tail(tail) => {
                let mut last: Vec<_> = indexed.iter().rev().filter(visible).take(*tail).collect();
                last.reverse();
                last
            }
        };

        let mut out = String::new();
        let lock_tag = if topic.locked { " [locked]" } else { "" };
        let tags_str = if topic.tags.is_empty() {
            String::new()
        } else {
            format!(" ({})", topic.tags.join(", "))
        };
        out.push_str(&format!(
            "# {} [{}]{}{}  {}\n",
            topic.title,
            topic.status,
            lock_tag,
            tags_str,
            topic.document_id.short(),
        ));

        if matches!(posts, ReadPosts::Since(_) | ReadPosts::Seqs(_)) {
            let plural = if topic.post_count == 1 { "" } else { "s" };
            out.push_str(&format!("{} visible post{plural} in topic\n", topic.post_count));
        }
        let mut posts_json = Vec::with_capacity(selected.len());
        if selected.is_empty() {
            if let ReadPosts::Since(n) = posts {
                out.push_str(&format!("(no posts after #{n})"));
            } else {
                out.push_str("(no matching posts)");
            }
        } else {
            for post in &selected {
                out.push('\n');
                let age = super::super::format::format_age_compact(post.snap.created_at as i64);
                let hidden_tag = if post.snap.excluded { " [hidden]" } else { "" };
                out.push_str(&format!("#{} @{} ({age}){hidden_tag}\n", post.number, post.author));

                let mut parent_number = None;
                if let Some(pid) = post.snap.parent_id
                    && let Some(parent) = by_id.get(&pid)
                {
                    parent_number = Some(parent.number);
                    if parent.snap.excluded && !include_hidden {
                        out.push_str(&format!("[re #{} (hidden)]\n", parent.number));
                    } else {
                        let preview = backref_preview(&parent.snap.content);
                        out.push_str(&format!(
                            "[re #{} @{}: \"{preview}\"]\n",
                            parent.number, parent.author
                        ));
                    }
                }
                out.push_str(&post.snap.content);
                if !post.snap.content.ends_with('\n') {
                    out.push('\n');
                }

                posts_json.push(serde_json::json!({
                    "number": post.number,
                    "block_id": post.snap.id.to_key(),
                    "author": post.author,
                    "author_id": post.snap.author().to_hex(),
                    "created_at": post.snap.created_at,
                    "status": post.snap.status.as_str(),
                    "excluded": post.snap.excluded,
                    "parent_number": parent_number,
                    "text": post.snap.content,
                }));
                match db.actor_post_author(post.snap.id) {
                    Ok(Some(id)) => posts_json.last_mut().unwrap()["author_actor_id"] = id.to_hex().into(),
                    Ok(None) => {}
                    Err(e) => return KjResult::Err(format!("kj board read: {e}")),
                }
            }
        }

        let data = serde_json::json!({
            "document_id": topic.document_id.to_hex(),
            "short_id": topic.document_id.short(),
            "board_id": topic.board_id.to_hex(),
            "slug": topic.slug,
            "title": topic.title,
            "status": topic.status.as_str(),
            "locked": topic.locked,
            "tags": topic.tags,
            "post_count": topic.post_count,
            "posts": posts_json,
        });
        KjResult::ok_typed_with_data(out.trim_end().to_string(), ContentType::Markdown, data)
    }

    pub(super) fn board_recent(
        &self,
        board_ref: Option<&str>,
        since: &str,
        limit: usize,
        include_hidden: bool,
        others_only: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let duration_ms = match parse_duration_ms(since) {
            Ok(ms) => ms,
            Err(e) => return KjResult::Err(format!("kj board recent: {e}")),
        };
        let since_ms = (now_millis() as i64).saturating_sub(duration_ms);

        let mut topics = {
            let db = self.kernel_db().lock();
            let board_filter = match board_ref {
                Some(r) => match self.resolve_board_read(r, caller, &db) {
                    Ok(ReadBoard::Found(b)) => Some(b.board_id),
                    Ok(ReadBoard::Uncreated) => {
                        return KjResult::ok_with_data("(no recent topics)", serde_json::Value::Array(Vec::new()));
                    }
                    Err(e) => return KjResult::Err(format!("kj board recent: {e}")),
                },
                None => None,
            };

            let query_limit = if include_hidden && !others_only { Some(limit) } else { None };
            match db.list_recent_topics(board_filter, Some(since_ms), query_limit) {
                Ok(rows) => rows,
                Err(e) => return KjResult::Err(format!("kj board recent: {e}")),
            }
        };

        if !include_hidden {
            topics.retain(|t| self.topic_has_visible_posts(t.document_id));
        }
        if others_only {
            let subject = crate::kj::ledger::filter_subject(&self.kernel_db().lock(), caller);
            topics.retain(|t| {
                self.block_store()
                    .non_draft_snapshots(t.document_id)
                    .ok()
                    .and_then(|snaps| {
                        snaps
                            .into_iter()
                            .rev()
                            .find(|b| include_hidden || !b.excluded)
                            .map(|b| b.author() != subject)
                    })
                    .unwrap_or(false)
            });
        }
        topics.truncate(limit);

        if topics.is_empty() {
            return KjResult::ok_with_data("(no recent topics)", serde_json::Value::Array(Vec::new()));
        }

        let db = self.kernel_db().lock();
        let mut board_labels: HashMap<BoardId, String> = HashMap::new();
        let mut lines = Vec::with_capacity(topics.len());
        let mut ids = Vec::with_capacity(topics.len());
        for t in &topics {
            let label = board_labels
                .entry(t.board_id)
                .or_insert_with(|| format_board_label(&db, t.board_id));
            lines.push(format_topic_line(t, Some(label.as_str())));
            ids.push(topic_json(t, label));
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(ids))
    }

    pub(super) async fn board_search(
        &self,
        query: &str,
        board_ref: Option<&str>,
        semantic: bool,
        limit: usize,
        caller: &KjCaller,
    ) -> KjResult {
        let board_filter = {
            let db = self.kernel_db().lock();
            match board_ref {
                Some(r) => match self.resolve_board_read(r, caller, &db) {
                    Ok(ReadBoard::Found(b)) => Some(b.board_id),
                    Ok(ReadBoard::Uncreated) => {
                        return KjResult::ok_with_data("(no matches)", serde_json::Value::Array(Vec::new()));
                    }
                    Err(e) => return KjResult::Err(format!("kj board search: {e}")),
                },
                None => None,
            }
        };

        if semantic {
            return self.board_search_semantic(query, board_filter, limit).await;
        }
        self.board_search_regex(query, board_filter, limit)
    }

    pub(super) async fn board_search_semantic(
        &self,
        query: &str,
        board_filter: Option<BoardId>,
        limit: usize,
    ) -> KjResult {
        let Some(index) = self.semantic_index() else {
            return KjResult::Err(
                "kj board search: semantic index is not configured; run `kj embedding show` to inspect configuration, or pass --regex"
                    .to_string(),
            );
        };

        let topic_ids: HashSet<ContextId> = {
            let db = self.kernel_db().lock();
            match db.list_topic_ids(board_filter) {
                Ok(ids) => ids.into_iter().collect(),
                Err(e) => return KjResult::Err(format!("kj board search: {e}")),
            }
        };

        if topic_ids.is_empty() {
            return KjResult::ok_with_data("(no matches)", serde_json::Value::Array(Vec::new()));
        }

        let hits = match index.search_in(query, &topic_ids, limit).await {
            Ok(h) => h,
            Err(e) => return KjResult::Err(format!("kj board search: semantic search failed: {e}")),
        };

        if hits.is_empty() {
            return KjResult::ok_with_data("(no matches)", serde_json::Value::Array(Vec::new()));
        }

        let topics: Vec<_> = {
            let db = self.kernel_db().lock();
            hits.into_iter()
                .filter_map(|hit| db.get_topic(hit.context_id).ok().flatten().map(|topic| (hit, topic)))
                .collect()
        };
        // Outside the db lock: the visibility check reads (and may load) the
        // topic's document, and loading takes the db lock itself.
        let topics: Vec<_> = topics
            .into_iter()
            .filter(|(_, topic)| self.topic_has_visible_posts(topic.document_id))
            .collect();
        let db = self.kernel_db().lock();
        let mut lines = Vec::with_capacity(topics.len());
        let mut data = Vec::with_capacity(topics.len());
        for (hit, topic) in topics {
            let board_label = format_board_label(&db, topic.board_id);
            lines.push(format!(
                "{:.2}  {}  {}/{}  {}",
                hit.score,
                topic.document_id.short(),
                board_label,
                topic.slug,
                topic.title,
            ));
            data.push(serde_json::Value::String(topic.document_id.short()));
        }

        if lines.is_empty() {
            return KjResult::ok_with_data("(no matches)", serde_json::Value::Array(Vec::new()));
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(data))
    }

    pub(super) fn board_search_regex(
        &self,
        query: &str,
        board_filter: Option<BoardId>,
        limit: usize,
    ) -> KjResult {
        let regex = match Regex::new(query) {
            Ok(r) => r,
            Err(e) => return KjResult::Err(format!("kj board search: invalid regex: {e}")),
        };

        // Snapshot topic metadata and board labels under a short DB lock so we
        // never hold the KernelDb mutex across the full-corpus block scan.
        let candidates: Vec<(BoardTopicRow, String)> = {
            let db = self.kernel_db().lock();
            let topic_ids = match db.list_topic_ids(board_filter) {
                Ok(ids) => ids,
                Err(e) => return KjResult::Err(format!("kj board search: {e}")),
            };
            let mut board_labels: HashMap<BoardId, String> = HashMap::new();
            let mut out = Vec::with_capacity(topic_ids.len());
            for doc_id in topic_ids {
                let Some(topic) = db.get_topic(doc_id).ok().flatten() else {
                    continue;
                };
                let label = board_labels
                    .entry(topic.board_id)
                    .or_insert_with(|| format_board_label(&db, topic.board_id))
                    .clone();
                out.push((topic, label));
            }
            out
        };

        struct RegexHit {
            short_id: String,
            board_label: String,
            slug: String,
            post_num: usize,
            author_id: PrincipalId,
            line: String,
        }
        let mut hits: Vec<RegexHit> = Vec::new();

        'outer: for (topic, board_label) in candidates {
            let Ok(snaps) = self.block_store().non_draft_snapshots(topic.document_id) else {
                continue;
            };
            let short_id = topic.document_id.short();

            for (idx, snap) in snaps.iter().enumerate() {
                if snap.excluded {
                    continue;
                }
                let post_num = idx + 1;
                for line in snap.content.lines() {
                    if regex.is_match(line) {
                        hits.push(RegexHit {
                            short_id: short_id.clone(),
                            board_label: board_label.clone(),
                            slug: topic.slug.clone(),
                            post_num,
                            author_id: snap.author(),
                            line: line.trim().to_string(),
                        });
                        if hits.len() >= limit {
                            break 'outer;
                        }
                    }
                }
            }
        }

        if hits.is_empty() {
            return KjResult::ok_with_data("(no matches)", serde_json::Value::Array(Vec::new()));
        }

        let author_names: HashMap<PrincipalId, String> = {
            let db = self.kernel_db().lock();
            let mut names = HashMap::new();
            for hit in &hits {
                names
                    .entry(hit.author_id)
                    .or_insert_with(|| db.name_for(hit.author_id));
            }
            names
        };

        let mut lines = Vec::with_capacity(hits.len());
        let mut data = Vec::with_capacity(hits.len());
        for hit in hits {
            let author = author_names
                .get(&hit.author_id)
                .map(String::as_str)
                .unwrap_or("unknown");
            lines.push(format!(
                "{}  {}/{}#{}  @{}: {}",
                hit.short_id, hit.board_label, hit.slug, hit.post_num, author, hit.line,
            ));
            data.push(serde_json::Value::String(format!(
                "{}#{}",
                hit.short_id, hit.post_num
            )));
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(data))
    }
}
