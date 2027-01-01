//! Block → display text, and block → semantic tone.
//!
//! Every function here is stateless: it maps block data to display strings
//! and to the [`BlockTone`] a client resolves against its own theme. No ECS,
//! no toolkit, no systems — just data transforms.

use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, DriftKind, ErrorCategory, Role, Status};
use kaijutsu_types::{ContextId, OutputData, OutputEntryType, OutputNode, ToolKind};
use std::fmt::Write;
use strum::EnumIter;

/// The color role a block asks its client's theme for.
///
/// One variant per color a client's theme names for block text, so the
/// resolver on the client side is a total function with no default arm: a
/// tone added here fails that match rather than silently painting a
/// fallback color. Which tone a block carries is [`block_tone`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter)]
pub enum BlockTone {
    /// A human's own text, and the shell they ran by hand.
    User,
    /// A model's reply.
    Assistant,
    /// Inner voice — de-emphasized.
    Thinking,
    /// A tool call still running.
    ToolCall,
    /// A tool result, or a tool-role block carrying one.
    ToolResult,
    /// A tool result that failed.
    ToolError,
    /// An `Error` block whose severity is `Warning`.
    ErrorWarning,
    /// An `Error` block whose severity is `Error` (the unremarkable case).
    ErrorSeverity,
    /// An `Error` block whose severity is `Fatal`.
    ErrorFatal,
    /// Drift pushed out of a context.
    DriftPush,
    /// Drift pulled in — distill and notification ride this one.
    DriftPull,
    /// A drift merge, and fork's structural edge.
    DriftMerge,
    /// A notification block.
    Notification,
    /// A resource block.
    Resource,
    /// Plain body text: a finished tool call reads as ordinary output.
    Foreground,
    /// Dimmed body text: system prose, traces, drift with no kind recorded.
    Dim,
}

impl BlockTone {
    /// Every tone, derived from the enum itself — a client's exhaustiveness
    /// test cannot fall behind a variant added here.
    pub fn all() -> impl Iterator<Item = BlockTone> {
        <Self as strum::IntoEnumIterator>::iter()
    }
}

/// The tone a block asks for, from its kind, role and status.
///
/// - User text and a human's own shell: [`BlockTone::User`]
/// - A model's reply: [`BlockTone::Assistant`]
/// - Thinking: [`BlockTone::Thinking`] (de-emphasized)
/// - A running tool call: [`BlockTone::ToolCall`]; a finished one reads as
///   ordinary output ([`BlockTone::Foreground`])
/// - A tool result: [`BlockTone::ToolResult`], or [`BlockTone::ToolError`]
///   when it failed
pub fn block_tone(block: &BlockSnapshot) -> BlockTone {
    match block.kind {
        // Task blocks currently share role-based coloring with Text/File.
        BlockKind::Text | BlockKind::File | BlockKind::Task => match block.role {
            Role::User => BlockTone::User,
            Role::Model => BlockTone::Assistant,
            Role::System => BlockTone::Dim,
            Role::Tool | Role::Asset => BlockTone::ToolResult,
        },
        BlockKind::Thinking => BlockTone::Thinking,
        BlockKind::ToolCall => {
            if block.role == Role::User {
                BlockTone::User // user-initiated shell — same tone as user text
            } else if block.status == Status::Done {
                BlockTone::Foreground
            } else {
                BlockTone::ToolCall
            }
        }
        BlockKind::ToolResult => {
            if block.is_error {
                BlockTone::ToolError
            } else {
                BlockTone::ToolResult
            }
        }
        BlockKind::Error => match block.error.as_ref().map(|e| e.severity) {
            Some(kaijutsu_types::ErrorSeverity::Warning) => BlockTone::ErrorWarning,
            Some(kaijutsu_types::ErrorSeverity::Fatal) => BlockTone::ErrorFatal,
            _ => BlockTone::ErrorSeverity,
        },
        BlockKind::Notification => BlockTone::Notification,
        BlockKind::Resource => BlockTone::Resource,
        BlockKind::Trace => BlockTone::Dim,
        BlockKind::Drift => match block.drift_kind {
            Some(DriftKind::Push) => BlockTone::DriftPush,
            Some(DriftKind::Pull) | Some(DriftKind::Distill) => BlockTone::DriftPull,
            Some(DriftKind::Merge) => BlockTone::DriftMerge,
            Some(DriftKind::Notification) => BlockTone::DriftPull,
            Some(DriftKind::Fork) => BlockTone::DriftMerge,
            None => BlockTone::Dim,
        },
    }
}

/// Looks up a sibling block by id within the same document, for resolving an
/// `Error` block's provenance (parent ToolResult/ToolCall, interrupted turn).
/// A client passes a closure over whatever index it already keeps, so this is
/// an O(1) lookup rather than a document scan.
pub type BlockLookup<'a> = &'a dyn Fn(&BlockId) -> Option<BlockSnapshot>;

/// Strip provider prefix from model name for compact display.
///
/// `"anthropic/claude-sonnet-4-5"` → `"claude-sonnet-4-5"`
/// `"claude-opus-4-6"` → `"claude-opus-4-6"`
fn truncate_model(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// Format a drift block with variant-specific visual treatment.
///
/// `local_ctx`: if provided, determines push direction arrow (→ outgoing, ← incoming).
fn format_drift_block(block: &BlockSnapshot, local_ctx: Option<ContextId>) -> String {
    let ctx_short = block
        .source_context
        .map(|c| c.short())
        .unwrap_or_else(|| "?".to_string());
    let model = block
        .source_model
        .as_deref()
        .map(truncate_model)
        .unwrap_or("unknown");
    let ctx_label = format!("@{}", ctx_short);

    // Determine direction arrow: → if we sent it, ← if we received it
    let arrow = match (local_ctx, block.source_context) {
        (Some(local), Some(source)) if source == local => "\u{2192}",
        _ => "\u{2190}",
    };

    match block.drift_kind {
        Some(DriftKind::Push) => {
            let preview = block.content.lines().next().unwrap_or("");
            format!("{} {} ({})  {}", arrow, ctx_label, model, preview)
        }
        Some(DriftKind::Pull) | Some(DriftKind::Distill) => {
            format!("pulled from {} ({})\n{}", ctx_label, model, block.content)
        }
        Some(DriftKind::Merge) => {
            format!(
                "\u{21c4} merged from {} ({})\n{}",
                ctx_label, model, block.content
            )
        }
        Some(DriftKind::Notification) => {
            let preview = block.content.lines().next().unwrap_or("");
            format!("\u{1f514} {}  {}", ctx_label, preview)
        }
        Some(DriftKind::Fork) => {
            format!("\u{2442} {}\n{}", ctx_label, block.content)
        }
        None => {
            format!(
                "~ {} ({})  {}",
                ctx_label,
                model,
                block.content.lines().next().unwrap_or("")
            )
        }
    }
}

/// Number of detail lines shown in a collapsed Error block's stub preview.
const ERROR_STUB_DETAIL_LINES: usize = 3;

/// Terminal/column width this module assumes when it caps the stub's detail
/// text — this module has no access to a client's real render width (see
/// the module doc: "nothing here knows what draws it"). Used only to size
/// `ERROR_STUB_DETAIL_CHARS`.
const ASSUMED_COLUMN_WIDTH: usize = 80;

/// Character budget for the stub's shown detail text, alongside
/// `ERROR_STUB_DETAIL_LINES`. A line count alone doesn't cap on-screen
/// height: a single line longer than `ASSUMED_COLUMN_WIDTH` characters
/// still wraps into more rows than the line cap implies.
const ERROR_STUB_DETAIL_CHARS: usize = ERROR_STUB_DETAIL_LINES * ASSUMED_COLUMN_WIDTH;

/// Total line budget a collapsed Error stub can occupy: provenance line,
/// summary line, up to `ERROR_STUB_DETAIL_LINES` detail lines, and a trailing
/// "N more lines" hint. A client sizing a row before it has the text reads
/// this, so a freshly seeded Error row isn't sized for the single line a
/// `Thinking` stub gets.
pub const ERROR_STUB_MAX_LINES: usize = 2 + ERROR_STUB_DETAIL_LINES + 1;

/// The key that toggles block collapse, for the stub's "N more lines" hint.
/// Mirrors the default `Action::CollapseToggle` binding (plain `c` in the
/// Navigation context) — this module cannot read a client's binding table,
/// so keep this in sync by hand if that binding ever moves.
const COLLAPSE_TOGGLE_KEY_HINT: &str = "c";

/// Format a `BlockKind::Error` block: a provenance line (what failed) always
/// first, then either the full summary+detail (expanded) or a capped stub
/// (collapsed) — errors are never dropped from the document, only their
/// on-screen footprint is capped (see CLAUDE.md "durable state" doctrine).
fn format_error_block(block: &BlockSnapshot, resolve_parent: BlockLookup) -> String {
    let provenance = error_provenance_line(block, resolve_parent);
    let detail = block.error.as_ref().and_then(|p| p.detail.as_deref());

    if block.collapsed {
        format_error_stub(&provenance, &block.content, detail)
    } else {
        match detail {
            Some(detail) => format!("{provenance}\n{}\n{detail}", block.content),
            None => format!("{provenance}\n{}", block.content),
        }
    }
}

/// Build the capped stub: provenance, summary, first `ERROR_STUB_DETAIL_LINES`
/// lines of detail (skipping any that lead by duplicating the summary), then
/// a truncation hint if detail was cut by the line count or the char budget.
fn format_error_stub(provenance: &str, summary: &str, detail: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str(provenance);
    out.push('\n');
    out.push_str(summary);

    let Some(detail) = detail else {
        return out;
    };
    let lines: Vec<&str> = detail.lines().collect();
    if lines.is_empty() {
        return out;
    }

    // Skip leading detail lines that exactly duplicate the summary (trimmed
    // equality, not a prefix match — a prefix match could eat a line that
    // legitimately starts with the same words but says more).
    let summary_trimmed = summary.trim();
    let mut start = 0;
    while start < lines.len() && lines[start].trim() == summary_trimmed {
        start += 1;
    }
    let lines = &lines[start..];
    if lines.is_empty() {
        return out;
    }

    let shown = lines.len().min(ERROR_STUB_DETAIL_LINES);
    let mut shown_text = lines[..shown].join("\n");

    // A line count alone doesn't cap on-screen height: a single line
    // longer than ASSUMED_COLUMN_WIDTH still wraps past the row budget the
    // line cap implies. Cap total characters too.
    let char_truncated = shown_text.chars().count() > ERROR_STUB_DETAIL_CHARS;
    if char_truncated {
        shown_text = shown_text.chars().take(ERROR_STUB_DETAIL_CHARS).collect();
        shown_text.push('\u{2026}');
    }
    out.push('\n');
    out.push_str(&shown_text);

    let remaining = lines.len() - shown;
    if remaining > 0 {
        out.push('\n');
        out.push_str(&format!(
            "\u{2026} {remaining} more line{} ({COLLAPSE_TOGGLE_KEY_HINT} to expand)",
            if remaining == 1 { "" } else { "s" }
        ));
    } else if char_truncated {
        out.push('\n');
        out.push_str(&format!(
            "\u{2026} truncated ({COLLAPSE_TOGGLE_KEY_HINT} to expand)"
        ));
    }
    out
}

/// Resolve provenance for an `Error` block's stub/expanded header by walking
/// `parent_id` (and for tool errors, one more hop from ToolResult to ToolCall).
fn error_provenance_line(block: &BlockSnapshot, resolve_parent: BlockLookup) -> String {
    let category = block.error.as_ref().map(|p| p.category);
    let prefix = match category {
        Some(c) => format!("{} error", c.as_str()),
        None => "error".to_string(),
    };

    let Some(parent_id) = block.parent_id else {
        return format!("{prefix} \u{2190} orphan (no parent recorded)");
    };
    let Some(parent) = resolve_parent(&parent_id) else {
        return format!("{prefix} \u{2190} orphan (parent block not found)");
    };

    if category == Some(ErrorCategory::Tool) {
        describe_tool_provenance(&prefix, &parent, resolve_parent)
    } else {
        format!("{prefix} \u{2190} {}", describe_block(&parent))
    }
}

/// Tool errors attach to the failed `ToolResult`; walk one more hop to its
/// `ToolCall` for the tool name and a per-call ordinal (the call's
/// agent-local `seq`, cheap and already on hand — no document scan needed).
fn describe_tool_provenance(prefix: &str, parent: &BlockSnapshot, resolve_parent: BlockLookup) -> String {
    let call = match parent.kind {
        BlockKind::ToolCall => Some(parent.clone()),
        BlockKind::ToolResult => parent.parent_id.and_then(|id| resolve_parent(&id)),
        _ => None,
    };
    match call {
        Some(c) if c.kind == BlockKind::ToolCall => {
            let name = c.tool_name.as_deref().unwrap_or("unknown tool");
            format!("{prefix} \u{2190} {name} (#{})", c.id.seq)
        }
        _ => format!("{prefix} \u{2190} orphan (tool call not found)"),
    }
}

fn drive_label(block: &BlockSnapshot) -> Option<String> {
    block.drive_source().map(|source| {
        if source == block.id.context_id { "self-drive".to_string() } else { format!("drive from {}", source.short()) }
    })
}

/// Human label for a resolved parent block — used for every non-Tool error
/// category (Stream, Rpc, Render, Parse, Validation, Kernel).
fn describe_block(block: &BlockSnapshot) -> String {
    match block.kind {
        BlockKind::Text => match block.role {
            Role::Model => "assistant turn".to_string(),
            Role::User => drive_label(block).unwrap_or_else(|| "user message".to_string()),
            Role::System => "system message".to_string(),
            Role::Tool | Role::Asset => "tool text".to_string(),
        },
        BlockKind::ToolCall => format!(
            "tool call {}",
            block.tool_name.as_deref().unwrap_or("(unnamed)")
        ),
        BlockKind::ToolResult => "tool result".to_string(),
        BlockKind::Thinking => "assistant thinking".to_string(),
        other => format!("{other:?} block"),
    }
}

/// Display a JSON value with real newlines in string values.
///
/// `serde_json::to_string_pretty` re-escapes newlines in string values as `\n`,
/// which renders as literal backslash-n in the UI. This walks the JSON tree and
/// outputs string content directly so embedded newlines display correctly.
fn display_json_value(value: &serde_json::Value, indent: usize) -> String {
    let pad = "  ".repeat(indent);
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => {
            let continuation_pad = "  ".repeat(indent + 1);
            let indented = s.replace('\n', &format!("\n{continuation_pad}"));
            format!("\"{indented}\"")
        }
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return "[]".to_string();
            }
            let inner_pad = "  ".repeat(indent + 1);
            let items: Vec<String> = arr
                .iter()
                .map(|v| format!("{inner_pad}{}", display_json_value(v, indent + 1)))
                .collect();
            format!("[\n{}\n{pad}]", items.join(",\n"))
        }
        serde_json::Value::Object(obj) => {
            if obj.is_empty() {
                return "{}".to_string();
            }
            let inner_pad = "  ".repeat(indent + 1);
            let entries: Vec<String> = obj
                .iter()
                .map(|(k, v)| format!("{inner_pad}\"{k}\": {}", display_json_value(v, indent + 1)))
                .collect();
            format!("{{\n{}\n{pad}}}", entries.join(",\n"))
        }
    }
}

/// Format tool call arguments as compact key: value lines.
///
/// Flat JSON objects render as `key: value` per line (unquoted strings).
/// Multiline string values show first line + `(N lines)` suffix.
/// Values > 60 chars are truncated. Total > 5 lines shows first 4 + count.
/// Non-object inputs fall through to `display_json_value`.
fn format_tool_args(value: &serde_json::Value) -> String {
    let obj = match value.as_object() {
        Some(o) if !o.is_empty() => o,
        _ => return display_json_value(value, 0),
    };

    let max_lines = 5;
    let max_value_len = 60;
    let mut lines: Vec<String> = Vec::new();

    for (key, val) in obj {
        let formatted = match val {
            serde_json::Value::String(s) => {
                let first_line = s.lines().next().unwrap_or("");
                let line_count = s.lines().count();
                if line_count > 1 {
                    let truncated = if first_line.len() > max_value_len {
                        format!("{}...", &first_line[..first_line.floor_char_boundary(max_value_len)])
                    } else {
                        first_line.to_string()
                    };
                    format!("{} ({} lines)", truncated, line_count)
                } else if s.len() > max_value_len {
                    format!("{}...", &s[..s.floor_char_boundary(max_value_len)])
                } else {
                    s.clone()
                }
            }
            serde_json::Value::Null => "null".to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            other => {
                let json = serde_json::to_string(other).unwrap_or_default();
                if json.len() > max_value_len {
                    format!("{}...", &json[..json.floor_char_boundary(max_value_len)])
                } else {
                    json
                }
            }
        };
        lines.push(format!("{}: {}", key, formatted));
    }

    if lines.len() > max_lines {
        let remaining = lines.len() - (max_lines - 1);
        lines.truncate(max_lines - 1);
        lines.push(format!("... ({} more)", remaining));
    }

    lines.join("\n")
}

/// Pre-computed layout for an OutputData table.
///
/// Maps each line's columns to byte ranges in the formatted text,
/// enabling per-cell coloring in the Vello rich content renderer.
pub struct OutputLayout {
    pub rows: Vec<OutputLayoutRow>,
}

/// Layout info for a single row in the formatted output.
#[allow(dead_code)]
pub struct OutputLayoutRow {
    /// Entry type of this row's node (for coloring the name column).
    pub entry_type: OutputEntryType,
    /// Whether this is a header row.
    pub is_header: bool,
    /// Byte start..end per column within the line.
    pub col_byte_ranges: Vec<(usize, usize)>,
    /// Byte offset of this line within the full formatted text.
    pub line_start: usize,
}

/// Compute layout mapping for a formatted OutputData table.
///
/// Returns `None` for non-tabular data (simple text, flat lists, trees).
/// The byte ranges reference positions in the string returned by `format_output_data`.
pub fn compute_output_layout(data: &OutputData, formatted_text: &str) -> Option<OutputLayout> {
    // Only tabular data gets rich coloring
    if data.as_text().is_some() {
        return None;
    }
    let is_tabular = data.headers.is_some() || data.is_tabular();
    let is_tree = !data.is_flat();
    let is_flat_names = !data.root.is_empty() && data.root.iter().all(|n| n.cells.is_empty());

    if !is_tabular && !is_tree && !is_flat_names {
        return None;
    }

    // For flat name lists: one name per line, full line = name column
    if !is_tabular && !is_tree && is_flat_names {
        let mut rows = Vec::new();
        let mut offset = 0;
        for node in &data.root {
            let name = node.display_name();
            rows.push(OutputLayoutRow {
                entry_type: node.entry_type,
                is_header: false,
                col_byte_ranges: vec![(offset, offset + name.len())],
                line_start: offset,
            });
            offset += name.len() + 1; // +1 for newline
        }
        return Some(OutputLayout { rows });
    }

    // For trees: compute byte ranges from indented lines
    if is_tree {
        let mut rows = Vec::new();
        let mut flat_nodes = Vec::new();
        fn collect_nodes(node: &OutputNode, flat: &mut Vec<OutputEntryType>) {
            flat.push(node.entry_type);
            for child in &node.children {
                collect_nodes(child, flat);
            }
        }
        for node in &data.root {
            collect_nodes(node, &mut flat_nodes);
        }

        let mut offset = 0;
        for (i, line) in formatted_text.lines().enumerate() {
            let entry_type = flat_nodes.get(i).copied().unwrap_or_default();
            rows.push(OutputLayoutRow {
                entry_type,
                is_header: false,
                col_byte_ranges: vec![(offset, offset + line.len())],
                line_start: offset,
            });
            offset += line.len() + 1;
        }
        return Some(OutputLayout { rows });
    }

    // Tabular: recompute column widths (same logic as format_output_table)
    let headers = data.headers.as_deref();
    let node_rows: Vec<Vec<&str>> = data
        .root
        .iter()
        .map(|node| {
            let mut row = vec![node.display_name()];
            row.extend(node.cells.iter().map(|s| s.as_str()));
            row
        })
        .collect();

    let header_cols = headers.map_or(0, |h| h.len());
    let max_row_cols = node_rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let num_cols = header_cols.max(max_row_cols);
    if num_cols == 0 {
        return None;
    }

    let mut widths = vec![0usize; num_cols];
    if let Some(hdrs) = headers {
        for (i, h) in hdrs.iter().enumerate() {
            widths[i] = widths[i].max(h.len());
        }
    }
    for row in &node_rows {
        for (i, cell) in row.iter().enumerate() {
            if i < num_cols {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }

    let gap = 2; // "  "
    let mut rows = Vec::new();
    let mut byte_offset = 0;

    // Header row
    if let Some(hdrs) = headers {
        let line_start = byte_offset;
        let mut col_ranges = Vec::new();
        let mut col_offset = byte_offset;
        for (i, h) in hdrs.iter().enumerate() {
            let start = col_offset;
            let end = start + h.len();
            col_ranges.push((start, end));
            if i + 1 < num_cols {
                col_offset = start + widths[i] + gap;
            } else {
                col_offset = end;
            }
        }
        let line_len = formatted_text.lines().next().map_or(0, |l| l.len());
        byte_offset += line_len + 1; // +1 for newline
        rows.push(OutputLayoutRow {
            entry_type: OutputEntryType::Text,
            is_header: true,
            col_byte_ranges: col_ranges,
            line_start,
        });
    }

    // Data rows
    for (row_idx, node_row) in node_rows.iter().enumerate() {
        let line_start = byte_offset;
        let mut col_ranges = Vec::new();
        let mut col_offset = byte_offset;
        for (i, &width) in widths.iter().enumerate() {
            let cell = node_row.get(i).copied().unwrap_or("");
            let start = col_offset;
            let end = start + cell.len();
            col_ranges.push((start, end));
            if i + 1 < num_cols {
                col_offset = start + width + gap;
            } else {
                col_offset = end;
            }
        }
        let line_idx = if headers.is_some() {
            row_idx + 1
        } else {
            row_idx
        };
        let line_len = formatted_text.lines().nth(line_idx).map_or(0, |l| l.len());
        byte_offset += line_len + 1;

        rows.push(OutputLayoutRow {
            entry_type: data.root[row_idx].entry_type,
            is_header: false,
            col_byte_ranges: col_ranges,
            line_start,
        });
    }

    Some(OutputLayout { rows })
}

/// Format structured `OutputData` into space-aligned text.
///
/// Dispatch order:
/// 1. Simple text → passthrough
/// 2. Tabular (has headers or cells) → `format_output_table()`
/// 3. Tree (has children) → indented tree
/// 4. Flat list (names only) → one name per line
/// 5. Fallback → `to_canonical_string()`
pub fn format_output_data(data: &OutputData) -> String {
    // 1. Simple text passthrough
    if let Some(text) = data.as_text() {
        return text.to_string();
    }

    // 2. Tabular
    if data.headers.is_some() || data.is_tabular() {
        return format_output_table(data);
    }

    // 3. Tree
    if !data.is_flat() {
        return format_output_tree(data);
    }

    // 4. Flat list (names only)
    if !data.root.is_empty() && data.root.iter().all(|n| n.cells.is_empty()) {
        return data
            .root
            .iter()
            .map(|n| n.display_name().to_string())
            .collect::<Vec<_>>()
            .join("\n");
    }

    // 5. Fallback
    data.to_canonical_string()
}

/// Format tabular OutputData as space-padded aligned columns.
fn format_output_table(data: &OutputData) -> String {
    let headers = data.headers.as_deref();

    // Build rows as [name, cell0, cell1, ...]
    let rows: Vec<Vec<&str>> = data
        .root
        .iter()
        .map(|node| {
            let mut row = vec![node.display_name()];
            row.extend(node.cells.iter().map(|s| s.as_str()));
            row
        })
        .collect();

    // Determine number of columns
    let header_cols = headers.map_or(0, |h| h.len());
    let max_row_cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let num_cols = header_cols.max(max_row_cols);

    if num_cols == 0 {
        return String::new();
    }

    // Calculate max width per column
    let mut widths = vec![0usize; num_cols];
    if let Some(hdrs) = headers {
        for (i, h) in hdrs.iter().enumerate() {
            widths[i] = widths[i].max(h.len());
        }
    }
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if i < num_cols {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }

    let gap = "  ";
    let mut lines = Vec::new();

    // Header line
    if let Some(hdrs) = headers {
        let line: String = hdrs
            .iter()
            .enumerate()
            .map(|(i, h)| {
                if i + 1 < num_cols {
                    format!("{:<width$}", h, width = widths[i])
                } else {
                    h.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(gap);
        lines.push(line);
    }

    // Data rows
    for row in &rows {
        let line: String = (0..num_cols)
            .map(|i| {
                let cell = row.get(i).copied().unwrap_or("");
                if i + 1 < num_cols {
                    format!("{:<width$}", cell, width = widths[i])
                } else {
                    cell.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(gap);
        lines.push(line);
    }

    lines.join("\n")
}

/// Format tree OutputData with indentation.
fn format_output_tree(data: &OutputData) -> String {
    let mut lines = Vec::new();
    for node in &data.root {
        format_tree_node(node, 0, &mut lines);
    }
    lines.join("\n")
}

fn format_tree_node(node: &OutputNode, depth: usize, lines: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    if node.cells.is_empty() {
        lines.push(format!("{}{}", indent, node.display_name()));
    } else {
        let cells = node.cells.join("  ");
        lines.push(format!("{}{}  {}", indent, node.display_name(), cells));
    }
    for child in &node.children {
        format_tree_node(child, depth + 1, lines);
    }
}

/// The mark that leads a folded block's line.
pub const FOLD_MARK: char = '\u{25b8}';

/// The most characters a fold line shows, the mark included. A longer line
/// is cut and ends in `…`. This module does not know the width it is drawn
/// at, so the cap bounds the line's height rather than fitting it.
pub const FOLD_LINE_MAX_CHARS: usize = 160;

/// What a folded block shows: one line led by [`FOLD_MARK`].
///
/// `▸ thinking · 14 lines · <summary>` for reasoning
/// (`crate::fold::thinking_stub`), and `▸ 312 lines · <last line>` for a
/// tool result (`crate::fold::tool_result_stub`, over the text
/// [`format_single_block`] shows for it, stderr included). `None` for every
/// other kind; a folded `Error` block keeps its own stub.
pub fn fold_line(block: &BlockSnapshot) -> Option<String> {
    let stub = match block.kind {
        BlockKind::Thinking => {
            crate::fold::thinking_stub(block.summary.as_deref(), &block.content)
        }
        BlockKind::ToolResult => crate::fold::tool_result_stub(&tool_result_text(block)),
        _ => return None,
    };
    let line: String = format!("{FOLD_MARK} {stub}")
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if line.chars().count() <= FOLD_LINE_MAX_CHARS {
        return Some(line);
    }
    let mut clipped: String = line.chars().take(FOLD_LINE_MAX_CHARS - 1).collect();
    clipped.push('\u{2026}');
    Some(clipped)
}

/// The text a `ToolResult` block shows: its structured output, or its
/// trimmed content, then its stderr; `✗` for a failure with neither.
fn tool_result_text(block: &BlockSnapshot) -> String {
    // Prefer structured OutputData when available
    let body = if let Some(ref output) = block.output {
        let formatted = format_output_data(output);
        if formatted.is_empty() {
            None
        } else {
            Some(formatted)
        }
    } else {
        let trimmed = block.content.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    // stderr is now stored separately from content (stdout). Surface it
    // after the body so failures/warnings stay visible in the UI — it
    // used to be merged into content at the source.
    let body = match (body, block.stderr.as_deref().map(str::trim)) {
        (Some(b), Some(err)) if !err.is_empty() => Some(format!("{b}\n{err}")),
        (None, Some(err)) if !err.is_empty() => Some(err.to_string()),
        (b, _) => b,
    };

    if block.is_error {
        match body {
            None => "\u{2717}".to_string(),
            Some(text) => text,
        }
    } else {
        body.unwrap_or_default()
    }
}

/// Format a single block for display.
///
/// Returns the formatted text for one block, including visual markers.
/// Trailing whitespace is always stripped — LLM streaming and tool output
/// commonly leave trailing newlines that inflate block height.
/// `local_ctx`: optional local context ID for drift push direction.
/// `resolve_parent`: sibling-block lookup, consulted only for `BlockKind::Error`
/// blocks to resolve provenance (what failed). Pass `&|_| None` where no
/// document is available (e.g. a block rendered outside its context).
pub fn format_single_block(
    block: &BlockSnapshot,
    local_ctx: Option<ContextId>,
    resolve_parent: BlockLookup,
) -> String {
    let raw = format_block_inner(block, local_ctx, resolve_parent);
    // Universal trim — catches trailing whitespace from any block kind
    // (Thinking, ToolResult with output data, File, Drift, etc.)
    let trimmed = raw.trim_end();
    if trimmed.len() == raw.len() {
        raw
    } else {
        trimmed.to_string()
    }
}

fn format_structured_kj(input: &str) -> Option<String> {
    let input: serde_json::Map<String, serde_json::Value> = serde_json::from_str(input).ok()?;
    if input.len() != 1 {
        return None;
    }
    let mut command = String::from("$ kj");
    for arg in input.get("argv")?.as_array()? {
        command.push(' ');
        push_kaish_word(&mut command, arg.as_str()?);
    }
    Some(command)
}

fn push_kaish_word(out: &mut String, word: &str) {
    // Keep ordinary identifiers readable without giving kaish a flag, number,
    // keyword, or other syntax to interpret. `--` is kj's option terminator.
    let bare = word.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && word.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !matches!(word, "local" | "if" | "for" | "while" | "case" | "function"
            | "break" | "continue" | "return" | "exit" | "true" | "false"
            | "string" | "int" | "float" | "bool");
    if word == "--" || bare {
        out.push_str(word);
    } else if !word.contains('\'') && !word.chars().any(escape_in_transcript) {
        out.push('\'');
        out.push_str(word);
        out.push('\'');
    } else {
        out.push('"');
        for ch in word.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '$' => out.push_str("\\$"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                ch if escape_in_transcript(ch) => {
                    write!(out, "\\u{:04x}", ch as u32).expect("writing to a String cannot fail");
                }
                ch => out.push(ch),
            }
        }
        out.push('"');
    }
}

fn escape_in_transcript(ch: char) -> bool {
    // In addition to terminal controls, expose directional controls and
    // Unicode line breaks so they cannot disguise the argument boundary.
    ch.is_control() || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Inner formatting dispatch — may produce trailing whitespace.
fn format_block_inner(
    block: &BlockSnapshot,
    local_ctx: Option<ContextId>,
    resolve_parent: BlockLookup,
) -> String {
    match block.kind {
        BlockKind::Thinking => {
            if block.collapsed {
                fold_line(block).unwrap_or_default()
            } else {
                format!("Thinking\n{}", block.content)
            }
        }
        BlockKind::Text => match drive_label(block) {
            Some(label) => format!("[{label}]\n{}", block.content),
            None => block.content.to_string(),
        },
        BlockKind::ToolCall => {
            let name = block.tool_name.as_deref().unwrap_or("unknown");
            if name == "kj" && block.role == Role::User && block.tool_kind == Some(ToolKind::Builtin) {
                // A malformed receipt must not expose fields through the generic tool renderer.
                return block.tool_input.as_deref().and_then(format_structured_kj)
                    .unwrap_or_else(|| name.to_string());
            }
            // For shell commands, show just the code value
            // For other tools, show "ToolName: primary_arg" on one line
            if let Some(ref input_str) = block.tool_input
                && let Ok(input_val) = serde_json::from_str::<serde_json::Value>(input_str)
            {
                if let Some(obj) = input_val.as_object() {
                    // Shell: show the code (with $ prefix for user-initiated)
                    if let Some(code) = obj.get("code").and_then(|v| v.as_str()) {
                        return if block.role == Role::User {
                            format!("$ {}", code)
                        } else {
                            code.to_string()
                        };
                    }
                    // Single-arg tool: "ToolName: value"
                    if obj.len() == 1 {
                        let (key, val) = obj.iter().next().unwrap();
                        let val_str = match val {
                            serde_json::Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        let _ = key; // suppress unused
                        return format!("{}: {}", name, val_str);
                    }
                    // Multi-arg: "ToolName: primary" then remaining args
                    if !obj.is_empty() {
                        let mut iter = obj.iter();
                        let (_, first_val) = iter.next().unwrap();
                        let primary = match first_val {
                            serde_json::Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        let mut output = format!("{}: {}", name, primary);
                        let remaining: serde_json::Map<String, serde_json::Value> =
                            iter.map(|(k, v)| (k.clone(), v.clone())).collect();
                        if !remaining.is_empty() {
                            let args = format_tool_args(&serde_json::Value::Object(remaining));
                            output.push('\n');
                            output.push_str(&args);
                        }
                        return output;
                    }
                }
                if !input_val.is_null() {
                    let args = format_tool_args(&input_val);
                    if !args.is_empty() {
                        return format!("{}: {}", name, args);
                    }
                }
            }
            name.to_string()
        }
        // A folded tool result still formats whole: the terminal client
        // draws its own fold stub over this text. A client that shows the
        // fold line asks `fold_line` for it.
        BlockKind::ToolResult => tool_result_text(block),
        BlockKind::File => {
            let path = block.file_path.as_deref().unwrap_or("file");
            format!("{}\n{}", path, block.content)
        }
        BlockKind::Drift => format_drift_block(block, local_ctx),
        BlockKind::Error => format_error_block(block, resolve_parent),
        BlockKind::Notification => {
            if let Some(ref payload) = block.notification {
                if let Some(ref detail) = payload.detail {
                    format!("{}\n{}", block.content, detail)
                } else {
                    block.content.clone()
                }
            } else {
                block.content.clone()
            }
        }
        BlockKind::Resource => {
            if let Some(ref payload) = block.resource {
                if let Some(ref text) = payload.text {
                    // Preview up to ~1 KB inline; truncation is a UI concern,
                    // LLM hydration uses RESOURCE_CONTENT_HYDRATION_BUDGET instead.
                    if text.chars().count() > 1024 {
                        let head: String = text.chars().take(1024).collect();
                        format!("{}\n{}\n...[truncated]", block.content, head)
                    } else {
                        format!("{}\n{}", block.content, text)
                    }
                } else if let Some(ref blob) = payload.blob_base64 {
                    let bytes = blob.len().saturating_mul(3) / 4;
                    format!("{}\n[binary: {} bytes]", block.content, bytes)
                } else {
                    block.content.clone()
                }
            } else {
                block.content.clone()
            }
        }
        BlockKind::Trace => block.content.clone(),
        // Minimal task representation until a dedicated task view exists.
        BlockKind::Task => format!("[{}] {}", block.task_status.as_str(), block.content),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockId, OutputData, OutputNode, PrincipalId, ToolKind};

    fn test_block_id() -> BlockId {
        BlockId::new(ContextId::new(), PrincipalId::new(), 0)
    }

    #[test]
    fn test_format_tool_args_flat_object() {
        let input = serde_json::json!({
            "path": "/etc/hosts",
            "limit": 10
        });
        let result = format_tool_args(&input);
        assert!(result.contains("path: /etc/hosts"));
        assert!(result.contains("limit: 10"));
    }

    #[test]
    fn test_format_tool_args_truncates_long_values() {
        let long_val = "x".repeat(80);
        let input = serde_json::json!({ "data": long_val });
        let result = format_tool_args(&input);
        assert!(result.contains("..."));
        assert!(result.len() < 80);
    }

    #[test]
    fn test_format_tool_args_truncates_on_char_boundary() {
        // '—' is 3 bytes; 59 ASCII bytes puts it across the 60-byte cut.
        let straddle = format!("{}—tail", "x".repeat(59));
        let input = serde_json::json!({
            "single": straddle,
            "multi": format!("{}\nsecond", straddle),
            "nested": [straddle],
        });
        let result = format_tool_args(&input);
        assert!(result.contains("single: "));
        assert!(result.contains("(2 lines)"));
        assert!(result.contains("..."));
    }

    #[test]
    fn test_format_tool_args_multiline_string() {
        let input = serde_json::json!({
            "content": "line1\nline2\nline3\nline4"
        });
        let result = format_tool_args(&input);
        assert!(result.contains("line1"));
        assert!(result.contains("(4 lines)"));
    }

    #[test]
    fn test_format_tool_args_many_keys_truncated() {
        let input = serde_json::json!({
            "a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6
        });
        let result = format_tool_args(&input);
        assert!(result.contains("... ("));
        assert!(result.contains("more)"));
    }

    #[test]
    fn test_format_tool_args_empty_object() {
        let input = serde_json::json!({});
        let result = format_tool_args(&input);
        assert_eq!(result, "{}");
    }

    #[test]
    fn test_format_tool_args_non_object() {
        let input = serde_json::json!("just a string");
        let result = format_tool_args(&input);
        assert!(result.contains("just a string"));
    }

    #[test]
    fn test_tool_call_plain_text() {
        let block = BlockSnapshot::tool_call(
            test_block_id(),
            None,
            ToolKind::Mcp,
            "read_file",
            serde_json::json!({"path": "/etc/hosts"}),
            Role::Model,
            None,
        );
        let result = format_single_block(&block, None, &|_| None);
        // New format: "ToolName: primary_arg" — no status tag, no box chars
        assert!(!result.contains('┌'));
        assert!(!result.contains('└'));
        assert!(result.contains("read_file"));
        assert!(result.contains("/etc/hosts"));
        // Status tag moved to border label — not in body
        assert!(!result.contains("[running]"));
    }

    #[test]
    fn test_tool_call_empty_args() {
        let mut block = BlockSnapshot::tool_call(
            test_block_id(),
            None,
            ToolKind::Mcp,
            "list_all",
            serde_json::json!(null),
            Role::Model,
            None,
        );
        block.status = Status::Done;
        let result = format_single_block(&block, None, &|_| None);
        assert_eq!(result, "list_all");
    }

    #[test]
    fn test_tool_result_success_empty() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let result_block = BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            call_id,
            ToolKind::Mcp,
            "",
            false,
            Some(0),
            None,
        );
        let result = format_single_block(&result_block, None, &|_| None);
        assert_eq!(result, "");
    }

    #[test]
    fn test_format_output_table_with_headers() {
        let data = OutputData::table(
            vec!["PID".into(), "NAME".into(), "STATUS".into()],
            vec![
                OutputNode::new("1").with_cells(vec!["init".into(), "running".into()]),
                OutputNode::new("42").with_cells(vec!["bash".into(), "sleeping".into()]),
                OutputNode::new("1337").with_cells(vec!["vim".into(), "running".into()]),
            ],
        );
        let result = format_output_data(&data);
        assert!(!result.contains('\t'), "should not contain tabs");
        // Check alignment: PID column should be padded to 4 chars ("1337")
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 4); // header + 3 rows
        assert!(lines[0].starts_with("PID "));
        assert!(lines[1].starts_with("1   "));
        assert!(lines[3].starts_with("1337"));
    }

    #[test]
    fn test_format_output_table_no_headers() {
        let data = OutputData::nodes(vec![
            OutputNode::new("foo").with_cells(vec!["100".into()]),
            OutputNode::new("barbaz").with_cells(vec!["2".into()]),
        ]);
        let result = format_output_data(&data);
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("foo   "));
        assert!(lines[1].starts_with("barbaz"));
    }

    #[test]
    fn test_format_output_simple_text() {
        let data = OutputData::text("hello world");
        assert_eq!(format_output_data(&data), "hello world");
    }

    #[test]
    fn test_format_output_flat_list() {
        let data = OutputData::nodes(vec![
            OutputNode::new("alpha"),
            OutputNode::new("beta"),
            OutputNode::new("gamma"),
        ]);
        assert_eq!(format_output_data(&data), "alpha\nbeta\ngamma");
    }

    #[test]
    fn test_format_output_tree() {
        let data = OutputData::nodes(vec![OutputNode::new("src").with_children(vec![
            OutputNode::new("main.rs"),
            OutputNode::new("lib").with_children(vec![OutputNode::new("utils.rs")]),
        ])]);
        let result = format_output_data(&data);
        let lines: Vec<&str> = result.lines().collect();
        assert_eq!(lines[0], "src");
        assert_eq!(lines[1], "  main.rs");
        assert_eq!(lines[2], "  lib");
        assert_eq!(lines[3], "    utils.rs");
    }

    #[test]
    fn test_tool_result_with_output_data() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let output = OutputData::table(
            vec!["PID".into(), "CMD".into()],
            vec![
                OutputNode::new("1").with_cells(vec!["init".into()]),
                OutputNode::new("2").with_cells(vec!["bash".into()]),
            ],
        );
        let mut block = BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            call_id,
            ToolKind::Shell,
            "1\tinit\n2\tbash",
            false,
            Some(0),
            None,
        );
        block.output = Some(output);
        let result = format_single_block(&block, None, &|_| None);
        assert!(!result.contains('\t'), "should use OutputData, not raw TSV");
        assert!(result.contains("PID"));
        assert!(result.contains("init"));
    }

    #[test]
    fn test_compute_output_layout_table_byte_ranges() {
        use kaijutsu_types::OutputEntryType;
        let data = OutputData::table(
            vec!["NAME".into(), "SIZE".into()],
            vec![
                OutputNode::new("foo")
                    .with_entry_type(OutputEntryType::File)
                    .with_cells(vec!["100".into()]),
                OutputNode::new("bar")
                    .with_entry_type(OutputEntryType::Directory)
                    .with_cells(vec!["4096".into()]),
            ],
        );
        let text = format_output_data(&data);
        let layout = compute_output_layout(&data, &text).expect("should produce layout");
        assert_eq!(layout.rows.len(), 3); // header + 2 data rows

        // Header row
        assert!(layout.rows[0].is_header);
        let (hs, he) = layout.rows[0].col_byte_ranges[0];
        assert_eq!(&text[hs..he], "NAME");

        // First data row — name column
        assert!(!layout.rows[1].is_header);
        let (ns, ne) = layout.rows[1].col_byte_ranges[0];
        assert_eq!(&text[ns..ne], "foo");
        assert_eq!(layout.rows[1].entry_type, OutputEntryType::File);

        // Second data row — name column
        let (ns2, ne2) = layout.rows[2].col_byte_ranges[0];
        assert_eq!(&text[ns2..ne2], "bar");
        assert_eq!(layout.rows[2].entry_type, OutputEntryType::Directory);
    }

    #[test]
    fn test_compute_output_layout_flat_list() {
        use kaijutsu_types::OutputEntryType;
        let data = OutputData::nodes(vec![
            OutputNode::new("src").with_entry_type(OutputEntryType::Directory),
            OutputNode::new("main.rs").with_entry_type(OutputEntryType::File),
        ]);
        let text = format_output_data(&data);
        let layout = compute_output_layout(&data, &text).expect("should produce layout");
        assert_eq!(layout.rows.len(), 2);
        assert_eq!(layout.rows[0].entry_type, OutputEntryType::Directory);
        assert_eq!(layout.rows[1].entry_type, OutputEntryType::File);

        let (s, e) = layout.rows[0].col_byte_ranges[0];
        assert_eq!(&text[s..e], "src");
    }

    #[test]
    fn test_compute_output_layout_simple_text_returns_none() {
        let data = OutputData::text("hello");
        let text = format_output_data(&data);
        assert!(compute_output_layout(&data, &text).is_none());
    }

    #[test]
    fn test_user_shell_tool_call_has_dollar_prefix() {
        let block = BlockSnapshot::tool_call(
            test_block_id(),
            None,
            ToolKind::Shell,
            "shell",
            serde_json::json!({"code": "cargo check"}),
            Role::User,
            None,
        );
        let result = format_single_block(&block, None, &|_| None);
        assert_eq!(result, "$ cargo check");
    }

    #[test]
    fn test_model_shell_tool_call_no_prefix() {
        let block = BlockSnapshot::tool_call(
            test_block_id(),
            None,
            ToolKind::Shell,
            "shell",
            serde_json::json!({"code": "cargo check"}),
            Role::Model,
            None,
        );
        let result = format_single_block(&block, None, &|_| None);
        assert_eq!(result, "cargo check");
    }

    // ------------------------------------------------------------------
    // BlockTone — the color role a block asks its client's theme for
    // ------------------------------------------------------------------

    fn shell_call(role: Role) -> BlockSnapshot {
        BlockSnapshot::tool_call(
            test_block_id(),
            None,
            ToolKind::Shell,
            "shell",
            serde_json::json!({"code": "ls"}),
            role,
            None,
        )
    }

    /// A human's own shell reads as the human's own text, not as a tool call.
    #[test]
    fn user_shell_tool_call_takes_the_user_tone() {
        assert_eq!(block_tone(&shell_call(Role::User)), BlockTone::User);
    }

    /// A model's tool call is only "in flight" colored while it is running;
    /// once it is `Done` its output is ordinary body text.
    #[test]
    fn model_tool_call_tone_follows_status() {
        let mut block = shell_call(Role::Model);
        assert_eq!(block_tone(&block), BlockTone::ToolCall, "still running");
        block.status = Status::Done;
        assert_eq!(block_tone(&block), BlockTone::Foreground, "finished");
    }

    #[test]
    fn a_drive_names_the_sending_context_in_the_transcript_and_in_errors() {
        let source = ContextId::new();
        let mut block = BlockSnapshot::text(test_block_id(), None, Role::User, "check this");
        assert_eq!(format_single_block(&block, None, &|_| None), "check this");
        block.source_context = Some(source);
        let label = format!("drive from {}", source.short());
        assert_eq!(format_single_block(&block, None, &|_| None), format!("[{label}]\ncheck this"));
        assert_eq!(describe_block(&block), label);
        block.source_context = Some(block.id.context_id);
        assert_eq!(describe_block(&block), "self-drive");
    }

    #[test]
    fn text_block_tone_follows_role() {
        let id = test_block_id();
        for (role, tone) in [
            (Role::User, BlockTone::User),
            (Role::Model, BlockTone::Assistant),
            (Role::System, BlockTone::Dim),
            (Role::Tool, BlockTone::ToolResult),
        ] {
            let block = BlockSnapshot::text(id, None, role, "hi");
            assert_eq!(block_tone(&block), tone, "role {role:?}");
        }
    }

    /// A rotation receipt is a typed log notification by the system
    /// principal: it takes the notification tone and shows its note once, not
    /// as a system instruction's dim text.
    #[test]
    fn a_rotation_receipt_renders_as_a_notification() {
        let payload = kaijutsu_types::NotificationPayload {
            instance: "kernel.rotate".into(),
            kind: kaijutsu_types::NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Info),
            tools: Vec::new(),
            count: None,
            detail: None,
        };
        let block = BlockSnapshot::notification_block(
            BlockId::new(ContextId::new(), PrincipalId::system(), 0),
            None,
            payload,
            "Rotated from 'seat' (abc) and migrated its conversation.",
        );
        assert_eq!(block_tone(&block), BlockTone::Notification);
        assert_eq!(format_single_block(&block, None, &|_| None), "Rotated from 'seat' (abc) and migrated its conversation.");
    }

    #[test]
    fn failed_tool_result_takes_the_error_tone() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let mut block = BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            call_id,
            ToolKind::Shell,
            "boom",
            true,
            Some(1),
            None,
        );
        assert_eq!(block_tone(&block), BlockTone::ToolError);
        block.is_error = false;
        assert_eq!(block_tone(&block), BlockTone::ToolResult);
    }

    #[test]
    fn error_block_tone_follows_severity() {
        let (_, _, mut block) = tool_error_chain();
        assert_eq!(block_tone(&block), BlockTone::ErrorSeverity);
        block.error.as_mut().unwrap().severity = kaijutsu_types::ErrorSeverity::Warning;
        assert_eq!(block_tone(&block), BlockTone::ErrorWarning);
        block.error.as_mut().unwrap().severity = kaijutsu_types::ErrorSeverity::Fatal;
        assert_eq!(block_tone(&block), BlockTone::ErrorFatal);
    }

    #[test]
    fn drift_tone_splits_push_pull_and_merge() {
        let mut block = BlockSnapshot::text(test_block_id(), None, Role::Model, "d");
        block.kind = BlockKind::Drift;
        for (kind, tone) in [
            (DriftKind::Push, BlockTone::DriftPush),
            (DriftKind::Pull, BlockTone::DriftPull),
            (DriftKind::Distill, BlockTone::DriftPull),
            (DriftKind::Notification, BlockTone::DriftPull),
            (DriftKind::Merge, BlockTone::DriftMerge),
            (DriftKind::Fork, BlockTone::DriftMerge),
        ] {
            block.drift_kind = Some(kind);
            assert_eq!(block_tone(&block), tone, "drift kind {kind:?}");
        }
        block.drift_kind = None;
        assert_eq!(block_tone(&block), BlockTone::Dim, "no kind recorded");
    }

    #[test]
    fn test_tool_result_success_short() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let result_block = BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            call_id,
            ToolKind::Mcp,
            "file contents here",
            false,
            Some(0),
            None,
        );
        let result = format_single_block(&result_block, None, &|_| None);
        assert_eq!(result, "file contents here");
    }

    #[test]
    fn test_trim_end_all_block_kinds() {
        // Text block — trailing whitespace stripped
        let mut block = BlockSnapshot::text(test_block_id(), None, Role::Model, "hello\n\n\n");
        assert_eq!(format_single_block(&block, None, &|_| None), "hello");

        // Thinking block — trailing whitespace stripped
        block.kind = BlockKind::Thinking;
        block.content = "deep thought\n\n\n".to_string();
        let result = format_single_block(&block, None, &|_| None);
        assert_eq!(result, "Thinking\ndeep thought");

        // ToolResult with trailing whitespace
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let mut result_block = BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            call_id,
            ToolKind::Shell,
            "output\n\n\n",
            false,
            Some(0),
            None,
        );
        assert_eq!(format_single_block(&result_block, None, &|_| None), "output");

        // ToolResult with OutputData text having trailing whitespace
        result_block.output = Some(OutputData::text("table output\n\n\n"));
        assert_eq!(format_single_block(&result_block, None, &|_| None), "table output");
    }

    // ------------------------------------------------------------------
    // BlockKind::Error — provenance line, stub cap, and full expanded view
    // ------------------------------------------------------------------

    fn tool_error_chain() -> (BlockSnapshot, BlockSnapshot, BlockSnapshot) {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let call_id = BlockId::new(ctx, agent, 0);
        let call = BlockSnapshot::tool_call(
            call_id,
            None,
            ToolKind::Shell,
            "shell",
            serde_json::json!({"code": "false"}),
            Role::Model,
            None,
        );
        let result_id = BlockId::new(ctx, agent, 1);
        let result = BlockSnapshot::tool_result(
            result_id,
            call_id,
            ToolKind::Shell,
            "",
            true,
            Some(1),
            None,
        );
        let error_id = BlockId::new(ctx, agent, 2);
        let payload = kaijutsu_types::ErrorPayload {
            category: kaijutsu_types::ErrorCategory::Tool,
            severity: kaijutsu_types::ErrorSeverity::Error,
            code: None,
            detail: Some("line1\nline2".to_string()),
            span: None,
            source_kind: Some(BlockKind::ToolResult),
        };
        let error_block = BlockSnapshot::error_for(error_id, result_id, payload, "tool error: boom");
        (call, result, error_block)
    }

    #[test]
    fn error_block_expanded_shows_tool_provenance_and_full_detail() {
        let (call, result, error_block) = tool_error_chain();
        let siblings = vec![call, result];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap(), "tool error \u{2190} shell (#0)");
        assert_eq!(lines.next().unwrap(), "tool error: boom");
        assert_eq!(lines.next().unwrap(), "line1");
        assert_eq!(lines.next().unwrap(), "line2");
        assert!(lines.next().is_none(), "expanded view has no truncation hint");
    }

    #[test]
    fn error_block_collapsed_caps_detail_at_three_lines_with_a_hint() {
        let (call, result, mut error_block) = tool_error_chain();
        error_block.collapsed = true;
        error_block.error.as_mut().unwrap().detail =
            Some("l1\nl2\nl3\nl4\nl5".to_string());
        let siblings = vec![call, result];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                "tool error \u{2190} shell (#0)",
                "tool error: boom",
                "l1",
                "l2",
                "l3",
                "\u{2026} 2 more lines (c to expand)",
            ]
        );
    }

    #[test]
    fn error_block_collapsed_singular_hint_for_one_remaining_line() {
        let (call, result, mut error_block) = tool_error_chain();
        error_block.collapsed = true;
        error_block.error.as_mut().unwrap().detail = Some("l1\nl2\nl3\nl4".to_string());
        let siblings = vec![call, result];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        assert!(text.ends_with("\u{2026} 1 more line (c to expand)"));
    }

    #[test]
    fn error_block_collapsed_short_detail_has_no_hint() {
        let (call, result, mut error_block) = tool_error_chain();
        error_block.collapsed = true; // detail is already only 2 lines
        let siblings = vec![call, result];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        assert!(!text.contains("more line"));
        assert!(text.ends_with("line2"));
    }

    // ------------------------------------------------------------------
    // format_error_stub — summary/detail dedupe, and the char budget
    // alongside ERROR_STUB_DETAIL_LINES (docs/issues.md, "Error stub
    // polish: dedupe summary-vs-detail, cap wrapped height").
    // ------------------------------------------------------------------

    #[test]
    fn error_stub_skips_leading_detail_line_that_exactly_duplicates_summary() {
        let text = format_error_stub("prov", "boom: failed", Some("boom: failed\nreal detail"));
        assert_eq!(text, "prov\nboom: failed\nreal detail");
    }

    #[test]
    fn error_stub_keeps_leading_detail_line_that_only_shares_a_prefix_with_summary() {
        // Conservative rule: a prefix match could eat a line that
        // legitimately starts with the same words but says more.
        let text = format_error_stub("prov", "boom", Some("boom: extra context\nreal detail"));
        assert_eq!(text, "prov\nboom\nboom: extra context\nreal detail");
    }

    #[test]
    fn error_stub_skips_only_leading_duplicates_not_one_later() {
        // The second "boom" is not leading — it must stay.
        let text = format_error_stub("prov", "boom", Some("boom\nreal detail\nboom"));
        assert_eq!(text, "prov\nboom\nreal detail\nboom");
    }

    #[test]
    fn error_stub_caps_one_long_line_by_char_budget() {
        let long = "x".repeat(500);
        let text = format_error_stub("prov", "summary", Some(&long));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "prov");
        assert_eq!(lines[1], "summary");
        assert_eq!(lines[2].chars().count(), ERROR_STUB_DETAIL_CHARS + 1);
        assert!(lines[2].ends_with('\u{2026}'));
        assert_eq!(lines[3], "\u{2026} truncated (c to expand)");
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn error_stub_short_lines_still_capped_by_line_count_not_chars() {
        let text = format_error_stub("prov", "summary", Some("l1\nl2\nl3\nl4\nl5"));
        assert_eq!(
            text,
            "prov\nsummary\nl1\nl2\nl3\n\u{2026} 2 more lines (c to expand)"
        );
    }

    #[test]
    fn error_block_stream_provenance_names_the_interrupted_turn() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let turn_id = BlockId::new(ctx, agent, 0);
        let turn = BlockSnapshot::text(turn_id, None, Role::Model, "part of a reply...");
        let error_id = BlockId::new(ctx, agent, 1);
        let payload = kaijutsu_types::ErrorPayload {
            category: kaijutsu_types::ErrorCategory::Stream,
            severity: kaijutsu_types::ErrorSeverity::Error,
            code: None,
            detail: Some("connection reset".to_string()),
            span: None,
            source_kind: None,
        };
        let error_block = BlockSnapshot::error_for(error_id, turn_id, payload, "stream error: boom");
        let siblings = vec![turn];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        assert!(text.starts_with("stream error \u{2190} assistant turn\n"));
    }

    #[test]
    fn error_block_with_no_parent_id_is_reported_as_orphan() {
        let payload = kaijutsu_types::ErrorPayload {
            category: kaijutsu_types::ErrorCategory::Rpc,
            severity: kaijutsu_types::ErrorSeverity::Fatal,
            code: None,
            detail: None,
            span: None,
            source_kind: None,
        };
        let error_block =
            BlockSnapshot::system_error(test_block_id(), payload, "rpc error: connection lost");

        let text = format_single_block(&error_block, None, &|_| None);
        assert!(text.starts_with("rpc error \u{2190} orphan (no parent recorded)\n"));
    }

    #[test]
    fn error_block_with_unresolvable_parent_is_reported_as_orphan_not_omitted() {
        let (_, _, error_block) = tool_error_chain();
        // No lookup match at all — the parent ToolResult isn't in this
        // document (e.g. excluded past the mirror's window, or a bug).
        let text = format_single_block(&error_block, None, &|_| None);
        assert!(text.starts_with("tool error \u{2190} orphan (parent block not found)\n"));
    }

    #[test]
    fn error_block_tool_provenance_orphan_when_tool_call_missing() {
        let (_, result, error_block) = tool_error_chain();
        // The ToolResult resolves, but its own parent (the ToolCall) does not.
        let siblings = vec![result];
        let lookup = |id: &BlockId| siblings.iter().find(|b| &b.id == id).cloned();

        let text = format_single_block(&error_block, None, &lookup);
        assert!(text.starts_with("tool error \u{2190} orphan (tool call not found)\n"));
    }

    // ---- fold lines ------------------------------------------------------

    fn shell_result(content: &str) -> BlockSnapshot {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        BlockSnapshot::tool_result(
            BlockId::new(ctx, agent, 1),
            BlockId::new(ctx, agent, 0),
            ToolKind::Shell,
            content,
            false,
            Some(0),
            None,
        )
    }

    #[test]
    fn folded_reasoning_shows_its_length_and_the_kernels_summary() {
        let mut block = BlockSnapshot::text(test_block_id(), None, Role::Model, "a\nb\nc");
        block.kind = BlockKind::Thinking;
        block.summary = Some("Check resolve_nofollow first".to_string());
        assert_eq!(
            fold_line(&block).as_deref(),
            Some("\u{25b8} thinking · 3 lines · Check resolve_nofollow first")
        );

        block.collapsed = true;
        assert_eq!(
            format_single_block(&block, None, &|_| None),
            "\u{25b8} thinking · 3 lines · Check resolve_nofollow first",
            "a folded Thinking block formats as its fold line"
        );
    }

    #[test]
    fn folded_tool_result_shows_its_length_and_last_line() {
        let block = shell_result("Compiling\nRunning\ntest result: ok. 478 passed\n");
        assert_eq!(
            fold_line(&block).as_deref(),
            Some("\u{25b8} 3 lines · test result: ok. 478 passed")
        );
    }

    #[test]
    fn a_folded_tool_results_last_line_includes_stderr() {
        let mut block = shell_result("Compiling\n");
        block.stderr = Some("error: could not compile\n".to_string());
        assert_eq!(
            fold_line(&block).as_deref(),
            Some("\u{25b8} 2 lines · error: could not compile")
        );
    }

    #[test]
    fn a_fold_line_is_one_line_and_clipped() {
        let block = shell_result(&format!("first\n{}", "x".repeat(FOLD_LINE_MAX_CHARS * 2)));
        let line = fold_line(&block).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(line.chars().count(), FOLD_LINE_MAX_CHARS);
        assert!(line.ends_with('\u{2026}'));
    }

    #[test]
    fn only_reasoning_and_tool_results_have_a_fold_line() {
        let text = BlockSnapshot::text(test_block_id(), None, Role::Model, "hello");
        assert_eq!(fold_line(&text), None);
    }

    #[test]
    fn a_folded_tool_result_still_formats_whole() {
        // The terminal client draws its own fold stub over this text, so the
        // folded flag must not change what `format_single_block` returns for
        // a tool result.
        let mut block = shell_result("one\ntwo\n");
        block.collapsed = true;
        assert_eq!(format_single_block(&block, None, &|_| None), "one\ntwo");
    }
}
