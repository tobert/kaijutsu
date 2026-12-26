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
}
