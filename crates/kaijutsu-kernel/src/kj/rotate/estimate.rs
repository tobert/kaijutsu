//! Source payload carried by each rotate mode, before it writes new history.

use kaijutsu_cas::FileStore;
use kaijutsu_types::{BlockKind, BlockSnapshot, ToolKind};
use serde::Serialize;

use super::{ContextRow, KjDispatcher, KjResult, migration_filter, select_compact_tail};
use crate::blocks::{DropSpec, slim};
use crate::llm::hydrate::is_history_eligible;

const BYTE_BASIS: &str = "Model-visible history only: UTF-8 content, model-facing tool result text, and recorded media size (hash bytes if unavailable). Excludes system instructions and new lifecycle output, receipts, and any generated summary.";

#[derive(Default, Serialize)]
struct Size {
    blocks: usize,
    bytes: i64,
}

impl Size {
    fn add(&mut self, bytes: i64) {
        self.blocks += 1;
        self.bytes += bytes;
    }
}

#[derive(Default, Serialize)]
struct Breakdown {
    media: Size,
    tool_results: Size,
    thinking: Size,
    mcp: Size,
    other: Size,
}

impl Breakdown {
    fn category(&mut self, block: &BlockSnapshot) -> &mut Size {
        if slim::is_media(block) {
            return &mut self.media;
        }
        match block.kind {
            BlockKind::ToolCall | BlockKind::ToolResult if block.tool_kind == Some(ToolKind::Mcp) => &mut self.mcp,
            BlockKind::ToolResult => &mut self.tool_results,
            BlockKind::Thinking => &mut self.thinking,
            _ => &mut self.other,
        }
    }
}

fn payload_bytes(cas: &FileStore, block: &BlockSnapshot) -> i64 {
    if let Some(media) = slim::media_reference(Some(cas), block) {
        return media.size_bytes as i64;
    }
    if block.kind == BlockKind::ToolResult {
        return crate::llm::hydrate::model_tool_result_text(block, &block.content).len() as i64;
    }
    block.content.len() as i64
}

impl KjDispatcher {
    pub(super) fn estimate_rotation(
        &self,
        predecessor: &ContextRow,
        migration: Option<(&[String], Option<DropSpec>)>,
        compact: Option<usize>,
    ) -> Result<KjResult, String> {
        let source_id = predecessor.context_id;
        let store = self.block_store();
        let cas = self.kernel().cas();
        let mut summary_required = false;
        let (mode, drop, source, carried) = if let Some((entries, drop)) = migration {
            let (source, carried) = store.preview_fork_filtered(source_id, cas, |blocks| migration_filter(blocks, drop))
                .map_err(|e| e.to_string())?;
            ("migrate", entries, source, carried)
        } else if let Some(keep) = compact {
            let source = store.block_snapshots_without_held(source_id).map_err(|e| e.to_string())?;
            let selection = select_compact_tail(&source, keep);
            summary_required = !selection.earlier.is_empty();
            let carried = source.iter().filter(|b| selection.carried.contains(&b.id)).cloned().collect();
            ("compact", &[][..], source, carried)
        } else {
            let source = if store.contains(source_id) {
                store.block_snapshots_without_held(source_id).map_err(|e| e.to_string())?
            } else {
                Vec::new()
            };
            ("fresh", &[][..], source, Vec::new())
        };

        let kept_by_id: std::collections::HashMap<_, _> = carried.iter()
            .filter(|b| is_history_eligible(b)).map(|b| (b.id, b)).collect();
        let mut total = Size::default();
        let mut kept = Size::default();
        let mut changed = Size::default();
        let mut thinking = Size::default();
        let mut breakdown = Breakdown::default();
        for original in source.iter().filter(|b| is_history_eligible(b)) {
            let before = payload_bytes(cas, original);
            total.add(before);
            let after = if let Some(&copied) = kept_by_id.get(&original.id) {
                let unchanged = original.content_type == copied.content_type && original.content == copied.content
                    && original.model_content == copied.model_content && original.stderr == copied.stderr;
                let bytes = if unchanged { before } else { payload_bytes(cas, copied) };
                kept.add(bytes);
                if copied.kind == BlockKind::Thinking {
                    thinking.add(bytes);
                }
                if unchanged {
                    continue;
                }
                bytes
            } else {
                0
            };
            // A retained stub counts in both carried and changed; savings are net of stub bytes.
            changed.add(before - after);
            breakdown.category(original).add(before - after);
        }
        let estimated_tokens_saved = changed.bytes as f64 / 4.0;
        let reduction_percent = if total.bytes == 0 { 0.0 } else { 100.0 * changed.bytes as f64 / total.bytes as f64 };
        let id = source_id.to_hex();
        let name = predecessor.label.as_deref().unwrap_or("unlabeled");
        let mut text = format!(
            "Rotation estimate for {name} ({id}): {mode}; drop: {}\n\
             Source: {} blocks, {} bytes\n\
             Carried: {} blocks, {} bytes\n\
             Dropped or slimmed: {} blocks, {} bytes saved (net of stubs)",
            if drop.is_empty() { "none".to_string() } else { drop.join(",") },
            total.blocks, total.bytes, kept.blocks, kept.bytes, changed.blocks, changed.bytes,
        );
        for (name, size) in [
            ("media", &breakdown.media), ("tool_results", &breakdown.tool_results),
            ("thinking", &breakdown.thinking), ("mcp", &breakdown.mcp), ("other", &breakdown.other),
        ] {
            text.push_str(&format!("\n  {name}: {} blocks, {} bytes saved", size.blocks, size.bytes));
        }
        text.push_str(&format!(
            "\nThinking preserved: {} blocks, {} bytes\nEstimated token savings (bytes / 4): {:.1}; payload reduction: {:.1}%\n{BYTE_BASIS}",
            thinking.blocks, thinking.bytes, estimated_tokens_saved, reduction_percent,
        ));
        if summary_required {
            text.push_str("\nA compact rotation would summarize earlier history; no summary was generated.");
        }
        Ok(KjResult::ok_with_data(text, serde_json::json!({
            "source": { "context_id": id, "label": predecessor.label },
            "mode": mode,
            "drop": drop,
            "total": total,
            "carried": kept,
            "dropped_or_slimmed": changed,
            "breakdown": breakdown,
            "thinking_preserved": thinking,
            "estimated_tokens_saved": estimated_tokens_saved,
            "estimated_tokens_method": "net bytes saved / 4 (heuristic, not a token count)",
            "reduction_percent": reduction_percent,
            "byte_basis": BYTE_BASIS,
            "summary_required": summary_required,
        })))
    }
}
