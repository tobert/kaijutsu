//! Builds the ACP prompt text for a claimed Kaijutsu turn.

use std::collections::HashSet;

use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, PrincipalId, Role};

/// Tracks which context blocks have already been forwarded to the ACP agent.
#[derive(Debug, Default)]
pub struct PromptBuilder {
    session_principal: PrincipalId,
    seen: HashSet<BlockId>,
}

impl PromptBuilder {
    pub fn new(session_principal: PrincipalId) -> Self {
        Self {
            session_principal,
            seen: HashSet::new(),
        }
    }

    /// Build a compact tail of recent user/model text exchanges through the
    /// last block authored by `session_principal` for `<prior_context_tail>`.
    pub fn build_prior_context_tail(
        blocks: &[BlockSnapshot],
        session_principal: PrincipalId,
    ) -> Option<String> {
        let last_idx = blocks
            .iter()
            .rposition(|b| b.id.principal_id == session_principal)?;
        let snippets: Vec<String> = blocks[..=last_idx]
            .iter()
            .filter(|b| {
                !b.excluded
                    && b.kind == BlockKind::Text
                    && b.status != kaijutsu_types::Status::Error
                    && matches!(b.role, Role::User | Role::Model)
            })
            .filter_map(|b| {
                let body = b.content.trim();
                if body.is_empty() {
                    return None;
                }
                let role = if b.role == Role::User { "user" } else { "model" };
                Some(format!("[{role}] {}", truncate_chars(body, 600)))
            })
            .collect();
        let start = snippets.len().saturating_sub(8);
        let mut selected: Vec<String> = Vec::new();
        let mut total = 0_usize;
        for entry in snippets[start..].iter().rev() {
            let add_len = entry.len() + if selected.is_empty() { 0 } else { 2 };
            if !selected.is_empty() && total + add_len > 4000 {
                break;
            }
            total += add_len;
            selected.push(entry.clone());
        }
        selected.reverse();
        (!selected.is_empty()).then(|| selected.join("\n\n"))
    }

    /// Seed `seen` on sidecar re-attach so previously answered prompts are not
    /// re-sent while mid-turn drifts and queued prompts remain pending.
    ///
    /// When the kernel reports `last_settled_after`, only blocks up through
    /// that anchor (plus the session's own output blocks) are marked seen.
    /// Otherwise (for example after a kernel restart), falls back to marking
    /// through the last `session_principal` block unless a disconnect error
    /// block trails it.
    pub fn seed_reattached(
        &mut self,
        blocks: &[BlockSnapshot],
        last_settled_after: Option<BlockId>,
    ) {
        for block in blocks {
            if block.id.principal_id == self.session_principal {
                self.seen.insert(block.id);
            }
        }
        if let Some(idx) =
            last_settled_after.and_then(|anchor| blocks.iter().position(|b| b.id == anchor))
        {
            for block in &blocks[..=idx] {
                self.seen.insert(block.id);
            }
        } else if let Some(last_idx) = blocks
            .iter()
            .rposition(|b| b.id.principal_id == self.session_principal)
        {
            let trailing_disconnect = blocks[last_idx + 1..].iter().any(|b| {
                b.status == kaijutsu_types::Status::Error
                    && b.content.contains("sidecar driver disconnected")
            });
            if !trailing_disconnect {
                for block in &blocks[..=last_idx] {
                    self.seen.insert(block.id);
                }
            }
        }
    }

    /// Collect all unforwarded eligible blocks up to and including `after_block_id`.
    ///
    /// Returns `None` if no eligible block was found.
    pub fn build_turn_prompt(
        &mut self,
        blocks: &[BlockSnapshot],
        after_block_id: BlockId,
    ) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let after_pos = blocks.iter().position(|b| b.id == after_block_id);
        let slice = match after_pos {
            Some(idx) => &blocks[..=idx],
            None => blocks,
        };

        for block in slice {
            if self.seen.contains(&block.id) {
                continue;
            }
            let is_trigger = block.id == after_block_id;
            if block.excluded && !is_trigger {
                self.seen.insert(block.id);
                continue;
            }
            if block.id.principal_id == self.session_principal && !is_trigger {
                self.seen.insert(block.id);
                continue;
            }
            let formatted = match block.kind {
                BlockKind::Drift => {
                    let body = block.content.trim();
                    (!body.is_empty()).then(|| format!("<drift>\n{body}\n</drift>"))
                }
                BlockKind::Notification => {
                    let body = block.content.trim();
                    (!body.is_empty()).then(|| format!("<notification>\n{body}\n</notification>"))
                }
                BlockKind::Text if block.role == Role::User || is_trigger => {
                    let body = block.content.trim();
                    (!body.is_empty()).then(|| body.to_string())
                }
                BlockKind::Text => None,
                _ => None,
            };
            self.seen.insert(block.id);
            if let Some(text) = formatted {
                parts.push(text);
            }
        }

        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{ContextId, Status};

    fn make_block(
        ctx: ContextId,
        principal: PrincipalId,
        seq: u64,
        role: Role,
        kind: BlockKind,
        content: &str,
    ) -> BlockSnapshot {
        let mut snap = BlockSnapshot::text(BlockId::new(ctx, principal, seq), None, role, content);
        snap.kind = kind;
        snap.status = Status::Done;
        snap
    }

    #[test]
    fn bundles_drift_and_prompt_once_and_skips_own_outputs() {
        let ctx = ContextId::new();
        let owner = PrincipalId::new();
        let session = PrincipalId::for_agent_session("test:lbl");
        let mut builder = PromptBuilder::new(session);

        let b1 = make_block(ctx, owner, 1, Role::System, BlockKind::Drift, "context update");
        let b2 = make_block(ctx, session, 2, Role::Model, BlockKind::Text, "old reply");
        let b3 = make_block(ctx, owner, 3, Role::User, BlockKind::Text, "do the thing");

        let prompt = builder
            .build_turn_prompt(&[b1.clone(), b2, b3.clone()], b3.id)
            .expect("prompt");
        assert!(prompt.contains("<drift>\ncontext update\n</drift>"));
        assert!(prompt.contains("do the thing"));
        assert!(!prompt.contains("old reply"));

        // Second turn sees only new blocks.
        let b4 = make_block(ctx, owner, 4, Role::System, BlockKind::Notification, "[ping from ann]");
        let prompt2 = builder
            .build_turn_prompt(&[b1, b3, b4.clone()], b4.id)
            .expect("ping prompt");
        assert_eq!(prompt2, "<notification>\n[ping from ann]\n</notification>");
    }

    #[test]
    fn reattach_seeds_through_last_session_output_and_keeps_trailing_drift_unseen() {
        let ctx = ContextId::new();
        let owner = PrincipalId::new();
        let session = PrincipalId::for_agent_session("test:reattach");
        let mut builder = PromptBuilder::new(session);

        let b1 = make_block(ctx, owner, 1, Role::User, BlockKind::Text, "old prompt");
        let b2 = make_block(ctx, session, 2, Role::Model, BlockKind::Text, "old reply");
        let b3 = make_block(ctx, owner, 3, Role::System, BlockKind::Drift, "offline drift");
        let b4 = make_block(ctx, owner, 4, Role::User, BlockKind::Text, "new prompt");

        let tail = PromptBuilder::build_prior_context_tail(
            &[b1.clone(), b2.clone(), b3.clone(), b4.clone()],
            session,
        )
        .expect("prior tail");
        builder.seed_reattached(&[b1.clone(), b2.clone(), b3.clone(), b4.clone()], None);
        assert!(tail.contains("[user] old prompt"));
        assert!(tail.contains("[model] old reply"));
        assert!(!tail.contains("offline drift"));

        let prompt = builder
            .build_turn_prompt(&[b1, b2, b3, b4.clone()], b4.id)
            .expect("next turn prompt");
        assert!(prompt.contains("<drift>\noffline drift\n</drift>"));
        assert!(prompt.contains("new prompt"));
        assert!(!prompt.contains("old prompt"));
        assert!(!prompt.contains("old reply"));
    }

    #[test]
    fn reattach_with_settled_anchor_preserves_mid_turn_drift_and_queued_prompt_before_output() {
        let ctx = ContextId::new();
        let owner = PrincipalId::new();
        let session = PrincipalId::for_agent_session("test:anchor");
        let mut builder = PromptBuilder::new(session);

        let p1 = make_block(ctx, owner, 1, Role::User, BlockKind::Text, "first prompt");
        let d2 = make_block(ctx, owner, 2, Role::System, BlockKind::Drift, "mid-turn drift");
        let p2 = make_block(ctx, owner, 3, Role::User, BlockKind::Text, "queued prompt");
        let o1 = make_block(ctx, session, 4, Role::Model, BlockKind::Text, "first reply");
        let blocks = [p1.clone(), d2, p2.clone(), o1];

        builder.seed_reattached(&blocks, Some(p1.id));

        let prompt = builder
            .build_turn_prompt(&blocks, p2.id)
            .expect("queued turn prompt");
        assert!(prompt.contains("<drift>\nmid-turn drift\n</drift>"));
        assert!(prompt.contains("queued prompt"));
        assert!(!prompt.contains("first prompt"));
        assert!(!prompt.contains("first reply"));
    }
}
