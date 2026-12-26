//! Shader-drawn block borders (fieldset/legend style).
//!
//! `BlockBorderStyle` is pure data — an SDF border description consumed by
//! `shaders::sync_block_fx` and rasterized by `assets/shaders/block_fx.wesl`
//! against the block's MSDF-rendered content texture. No vello scene, no
//! child entities: the border lives entirely in `MaterialNode<BlockFxMaterial>`
//! uniforms on the surface's own entity.
//!
//! # Entity-free core
//!
//! [`compute_border_style`] and [`apply_focus_style`] are **entity-free** and
//! take [`BorderInputs`] — the handful of snapshot fields the decision
//! actually reads — rather than a `BlockSnapshot` or an ECS query. The
//! conversation surface (`view::surface::chrome`) carries the same struct in
//! its content cache and calls these directly, so there is exactly one place
//! the border rules live.

use bevy::prelude::*;

use kaijutsu_types::{BlockId, ErrorCategory, ErrorSeverity, Status, ToolKind};

use crate::ui::theme::Theme;
use crate::view::{BlockKind, BlockSnapshot, DriftKind, Role};

// ============================================================================
// COMPONENTS
// ============================================================================

/// Visual style for a block's border.
#[derive(Component, Debug, Clone, PartialEq, Reflect)]
#[reflect(Component)]
pub struct BlockBorderStyle {
    pub kind: BorderKind,
    pub color: Color,
    pub thickness: f32,
    pub corner_radius: f32,
    /// Padding inside the border (clearance for text).
    pub padding: BorderPadding,
    pub animation: BorderAnimation,
    /// Top label text (e.g. "tool call: grep", "thinking", "drift: push").
    #[reflect(ignore)]
    pub top_label: Option<String>,
    /// Bottom label text (e.g. "running", "done", "error").
    #[reflect(ignore)]
    pub bottom_label: Option<String>,
}

/// Simplified padding (top, bottom, left, right in pixels).
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct BorderPadding {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

impl Default for BorderPadding {
    fn default() -> Self {
        Self {
            top: 8.0,
            bottom: 6.0,
            left: 12.0,
            right: 12.0,
        }
    }
}

/// Measured label gap positions (pixel coordinates within the block texture).
///
/// Computed where font metrics are available. Read by `sync_block_fx()`
/// to populate the `label_gaps` shader uniform.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Reflect)]
#[reflect(Component)]
pub struct BorderLabelMetrics {
    /// Top label gap: horizontal start (px from left edge of node).
    pub top_gap_x0: f32,
    /// Top label gap: horizontal end (px from left edge of node).
    pub top_gap_x1: f32,
    /// Bottom label gap: horizontal start (px from left edge of node).
    pub bottom_gap_x0: f32,
    /// Bottom label gap: horizontal end (px from left edge of node).
    pub bottom_gap_x1: f32,
    /// Border inset from top edge (px). Moves border stroke inward so
    /// the label can straddle it fieldset/legend-style. 0 = default (1px AA inset).
    pub border_inset_top: f32,
    /// Border inset from bottom edge (px). 0 = default (1px AA inset).
    pub border_inset_bottom: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reflect, Default)]
pub enum BorderKind {
    /// No stroke; layout and captions remain visible.
    None,
    /// Complete rectangle border.
    #[default]
    Full,
    /// Horizontal rule along the top edge.
    TopAccent,
    /// Dashed rectangle (thinking).
    Dashed,
    /// Top + left + right edges, no bottom (tool call with result below).
    OpenBottom,
    /// Left + right + bottom edges, horizontal divider at top (tool result connected to call above).
    OpenTop,
    /// A single full-width horizontal rule through the node's vertical
    /// center — no box, no insets. Used only by the role-group divider; the
    /// label straddles a gap in the line via the same `label_gaps`
    /// mechanism as fieldset labels.
    CenterLine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Reflect, Default)]
pub enum BorderAnimation {
    /// Static border.
    #[default]
    None,
    /// Traveling light (running tool call).
    Chase,
    /// Breathing pulse (error).
    Pulse,
    /// Subtle breathing (thinking expanded).
    Breathe,
}

/// Per-block excluded state, propagated to ECS for shader-driven gutter indicator.
///
/// The `block_fx.wesl` shader draws a small SDF circle in the right gutter zone:
/// filled dot when included, hollow ring + strikethrough when excluded.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Reflect, Default)]
#[reflect(Component)]
pub struct BlockExcludedState(pub bool);

// ============================================================================
// SYSTEMS
// ============================================================================

/// Context for computing border labels (username, model name).
#[derive(Debug, Default, Clone)]
pub struct BorderContext {
    pub username: String,
    pub model: String,
    /// The open ask each waiting tool call is held on: the call's block id
    /// to the ask's short id (`connection::ledger::short_request_id`).
    pub waiting_on: std::collections::HashMap<BlockId, String>,
}

impl BorderContext {
    /// The caption for a block in `Status::Waiting`. A call held on a known
    /// ask names it; any other waiting block keeps the bare word. `call` is
    /// the tool call's block id: the block itself for a call, the paired
    /// call for a result.
    fn waiting_label(&self, call: BlockId) -> String {
        match self.waiting_on.get(&call) {
            Some(ask) => format!("waiting on ask {ask}"),
            None => "waiting".to_string(),
        }
    }
}

/// Everything [`compute_border_style`] reads out of a block.
///
/// A `Copy` projection of `BlockSnapshot`, deliberately narrow: it is what
/// lets the border rules run somewhere that has no snapshot in hand (the
/// surface's `BlockContentCache` stores one of these per block and never
/// touches the block store again). `content` collapses to the one question the
/// rules ask of it — is it blank — so the struct stays allocation-free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorderInputs {
    pub id: BlockId,
    pub kind: BlockKind,
    pub role: Role,
    pub status: Status,
    pub tool_kind: Option<ToolKind>,
    pub tool_call_id: Option<BlockId>,
    /// `content.trim().is_empty()` — an empty successful tool result draws no
    /// border at all.
    pub content_empty: bool,
    pub has_output: bool,
    pub is_error: bool,
    pub collapsed: bool,
    pub excluded: bool,
    pub drift_kind: Option<DriftKind>,
    /// `(category, severity)` from a structured error payload.
    pub error: Option<(ErrorCategory, ErrorSeverity)>,
    /// Unix milliseconds used to time error attention. Zero means unknown.
    pub error_at: u64,
}

impl BorderInputs {
    pub fn from_snapshot(block: &BlockSnapshot) -> Self {
        Self {
            id: block.id,
            kind: block.kind,
            role: block.role,
            status: block.status,
            tool_kind: block.tool_kind,
            tool_call_id: block.tool_call_id,
            content_empty: block.content.trim().is_empty(),
            has_output: block.output.is_some(),
            is_error: block.is_error,
            collapsed: block.collapsed,
            excluded: block.excluded,
            drift_kind: block.drift_kind,
            error: block.error.as_ref().map(|e| (e.category, e.severity)),
            // The wire carries no `updated_at`, so over RPC a failed result
            // times its attention from when the block was created.
            error_at: match block.kind {
                BlockKind::Error => block.created_at,
                BlockKind::ToolResult if block.is_error => block.updated_at.max(block.created_at),
                _ => 0,
            },
        }
    }

    /// Whether this block is a visible tool result. A paired result carries
    /// the status caption instead of its call.
    pub fn is_visible_tool_result(&self) -> bool {
        self.kind == BlockKind::ToolResult
            && (!self.content_empty || self.has_output || self.is_error || self.status == Status::Waiting)
    }
}

/// Decide border style for a block based on kind, status, and content.
///
/// Pure and entity-free — see the module docs. `has_result`: true if this
/// ToolCall block has a paired ToolResult below.
///
/// `font_size` scales the padding, and that padding is **layout**: the
/// surface path subtracts it from the wrap width (`view::surface::chrome`).
/// Changing it changes where lines break.
pub fn compute_border_style(
    block: &BorderInputs,
    theme: &Theme,
    ctx: &BorderContext,
    has_result: bool,
    font_size: f32,
) -> Option<BlockBorderStyle> {
    // Padding scales with font size: block_border_padding is a multiplier.
    // This defines the clearance between the border stroke and text content.
    let base = theme.block_border_padding * font_size;
    let padding = BorderPadding {
        top: base * 0.75,
        bottom: base * 0.6,
        left: base,
        // Extra right padding reserves space for the gutter inclusion indicator
        right: base * 1.5,
    };

    let mut result = match block.kind {
        BlockKind::ToolCall => {
            let (animation, color) = match block.status {
                Status::Running | Status::Pending => {
                    (BorderAnimation::Chase, theme.block_border_tool_call)
                }
                _ => (BorderAnimation::None, theme.block_border_tool_call),
            };

            // Top label: "COMMAND @username" for shell, "TOOL CALL model" for others
            let top_label = match block.tool_kind {
                Some(ToolKind::Shell) => {
                    if ctx.username.is_empty() {
                        "COMMAND".to_string()
                    } else {
                        format!("COMMAND @{}", ctx.username)
                    }
                }
                _ => {
                    if ctx.model.is_empty() {
                        "TOOL CALL".to_string()
                    } else {
                        let model = ctx.model.rsplit('/').next().unwrap_or(&ctx.model);
                        format!("TOOL CALL {}", model)
                    }
                }
            };

            // Status label on the call only when there's no result block yet
            let status_label = if has_result {
                None // status moves to the result's bottom label
            } else {
                match block.status {
                    Status::Running => Some("running".to_string()),
                    Status::Pending => Some("pending".to_string()),
                    Status::Done => Some("done".to_string()),
                    Status::Error => Some("error".to_string()),
                    Status::Waiting => Some(ctx.waiting_label(block.id)),
                    // A draft is what you are typing; labelling it "draft"
                    // would narrate the compose box back at you.
                    Status::Draft => None,
                }
            };

            Some(BlockBorderStyle {
                kind: BorderKind::TopAccent,
                color,
                thickness: theme.block_border_thickness,
                corner_radius: theme.block_border_corner_radius,
                padding: BorderPadding { top: base * 1.5, left: base * 2.0, ..padding },
                animation,
                top_label: Some(top_label),
                bottom_label: status_label,
            })
        }
        BlockKind::ToolResult => {
            if !block.is_visible_tool_result() && !block.excluded {
                return None; // empty success — no border
            }

            let has_paired_call = block.tool_call_id.is_some();
            let color = if block.status == Status::Waiting {
                theme.warning
            } else if block.is_error {
                theme.block_border_error
            } else {
                theme.block_border_tool_result
            };
            // Status label on the bottom
            let status_label = match block.status {
                Status::Running => Some("running".to_string()),
                Status::Pending => Some("pending".to_string()),
                Status::Done => None,
                Status::Error => Some("error".to_string()),
                Status::Waiting => Some(ctx.waiting_label(block.tool_call_id.unwrap_or(block.id))),
                // As above: a draft is the thing being typed, not a state to
                // report back.
                Status::Draft => None,
            };

            Some(BlockBorderStyle {
                kind: if block.is_error && block.status != Status::Waiting { BorderKind::TopAccent } else { BorderKind::None },
                color,
                thickness: theme.block_border_thickness,
                corner_radius: theme.block_border_corner_radius,
                padding: BorderPadding {
                    top: if has_paired_call {
                        base * 0.5
                    } else {
                        padding.top
                    },
                    ..padding
                },
                animation: BorderAnimation::None,
                top_label: None, // divider line, no label
                bottom_label: status_label,
            })
        }
        BlockKind::Thinking => {
            if block.collapsed {
                None // collapsed thinking — no border
            } else {
                Some(BlockBorderStyle {
                    kind: BorderKind::Dashed,
                    color: theme.block_border_thinking,
                    thickness: theme.block_border_thickness,
                    corner_radius: theme.block_border_corner_radius,
                    padding,
                    animation: BorderAnimation::Breathe,
                    top_label: Some("thinking".to_string()),
                    bottom_label: None,
                })
            }
        }
        BlockKind::Drift => match block.drift_kind {
            Some(DriftKind::Pull)
            | Some(DriftKind::Distill)
            | Some(DriftKind::Merge)
            | Some(DriftKind::Fork) => {
                let drift_label = match block.drift_kind {
                    Some(DriftKind::Pull) => "drift: pull",
                    Some(DriftKind::Distill) => "drift: distill",
                    Some(DriftKind::Merge) => "drift: merge",
                    Some(DriftKind::Fork) => "fork",
                    _ => "drift",
                };
                Some(BlockBorderStyle {
                    kind: BorderKind::Full,
                    color: theme.block_border_drift,
                    thickness: theme.block_border_thickness,
                    corner_radius: theme.block_border_corner_radius,
                    padding,
                    animation: BorderAnimation::None,
                    top_label: Some(drift_label.to_string()),
                    bottom_label: None,
                })
            }
            _ => None,
        },
        BlockKind::Text => {
            let color = match block.role {
                Role::User => theme.block_border_user,
                _ => theme.block_border_assistant,
            };
            (color.alpha() >= 0.01).then_some(BlockBorderStyle {
                kind: BorderKind::TopAccent,
                color,
                thickness: theme.block_border_thickness,
                corner_radius: theme.block_border_corner_radius,
                padding,
                animation: BorderAnimation::None,
                top_label: None,
                bottom_label: None,
            })
        }
        BlockKind::Error => {
            let (color, animation, border_kind) = match block.error.map(|(_, severity)| severity) {
                Some(ErrorSeverity::Warning) => (
                    theme.block_border_error_warning,
                    BorderAnimation::None,
                    BorderKind::Dashed,
                ),
                Some(ErrorSeverity::Fatal) => (
                    theme.block_border_error_fatal,
                    BorderAnimation::None,
                    BorderKind::Full,
                ),
                _ => (
                    theme.block_border_error,
                    BorderAnimation::None,
                    BorderKind::Full,
                ),
            };
            let severity_label = block
                .error
                .map(|(_, severity)| severity.as_str())
                .unwrap_or("error");
            let category_label = block
                .error
                .map(|(category, _)| category.as_str())
                .unwrap_or("error");
            Some(BlockBorderStyle {
                kind: border_kind,
                color,
                thickness: theme.block_border_thickness,
                corner_radius: theme.block_border_corner_radius,
                padding,
                animation,
                top_label: Some(format!("{} {}", category_label, severity_label)),
                bottom_label: None,
            })
        }
        // File, Drift Push/Commit — no border
        _ => None,
    };

    // Every excluded block names its state, including borderless prose.
    if block.excluded {
        let style = result.get_or_insert_with(|| BlockBorderStyle {
            kind: BorderKind::TopAccent,
            color: theme.fg_dim,
            thickness: theme.block_border_thickness,
            corner_radius: 0.0,
            padding,
            animation: BorderAnimation::None,
            top_label: None,
            bottom_label: None,
        });
        style.top_label = Some(match style.top_label.take() {
            Some(label) => format!("{label} · excluded"),
            None => "excluded".to_string(),
        });
    }

    // Excluded blocks stay quiet; the gutter stripe identifies their state.
    if block.excluded
        && let Some(ref mut style) = result
    {
        // Dim the border color to indicate exclusion
        let dimmed = style.color.with_alpha(style.color.alpha() * 0.35);
        style.color = dimmed;
        // Override animation — excluded blocks shouldn't animate
        style.animation = BorderAnimation::None;
    }

    result
}

/// Overlay keyboard-focus feedback (`FocusTarget.block_id`, moved by j/k)
/// onto a block's computed border style.
///
/// Focus lives on the border because the border is the only per-block
/// visual that can exist for every block kind: the previous indicator — a
/// 1.15× brighten of the plain-text color — changed zero pixels on
/// markdown blocks, whose spans carry their own theme brushes, so focus
/// moved with nothing on screen showing it (2026-08-04 live debug). Two
/// rules keep this overlay layout-neutral, so focusing a block can never
/// reflow its text:
///
/// - A block that already has a border keeps its kind, labels, animation,
///   and — critically — its padding; only the stroke color changes.
///   Padding feeds text layout on the surface path.
/// - A borderless block gains a minimal ring with ZERO padding — the same
///   clearance as no border at all, drawn purely by the `block_fx` shader.
pub fn apply_focus_style(
    style: Option<BlockBorderStyle>,
    focused: bool,
    theme: &Theme,
) -> Option<BlockBorderStyle> {
    if !focused {
        return style;
    }
    match style {
        Some(mut style) => {
            if style.kind == BorderKind::None {
                style.kind = BorderKind::TopAccent;
            }
            style.color = theme.block_border_focus;
            Some(style)
        }
        None => Some(BlockBorderStyle {
            kind: BorderKind::Full,
            color: theme.block_border_focus,
            thickness: theme.block_border_thickness,
            corner_radius: theme.block_border_corner_radius,
            padding: BorderPadding {
                top: 0.0,
                bottom: 0.0,
                left: 0.0,
                right: 0.0,
            },
            animation: BorderAnimation::None,
            top_label: None,
            bottom_label: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Focus over an existing border recolors the stroke and nothing else:
    /// kind, labels, animation, and padding all survive, so focusing a
    /// bordered block can never reflow its text or drop its labels.
    #[test]
    fn apply_focus_style_recolors_without_touching_layout() {
        let theme = Theme::default();
        let styled = BlockBorderStyle {
            kind: BorderKind::OpenBottom,
            color: theme.block_border_tool_call,
            thickness: 2.0,
            corner_radius: 3.0,
            padding: BorderPadding::default(),
            animation: BorderAnimation::Chase,
            top_label: Some("TOOL CALL".into()),
            bottom_label: Some("running".into()),
        };

        let focused = apply_focus_style(Some(styled.clone()), true, &theme)
            .expect("style must survive focus");
        assert_eq!(focused.color, theme.block_border_focus);
        assert_eq!(
            BlockBorderStyle { color: styled.color, ..focused },
            styled,
            "focus must change the stroke color and nothing else"
        );

        // Unfocused passes through untouched, Some or None.
        assert_eq!(apply_focus_style(Some(styled.clone()), false, &theme), Some(styled));
        assert_eq!(apply_focus_style(None, false, &theme), None);
    }

    fn call_inputs(id: BlockId, status: Status) -> BorderInputs {
        BorderInputs {
            id,
            kind: BlockKind::ToolCall,
            role: Role::Model,
            status,
            tool_kind: None,
            tool_call_id: None,
            content_empty: false,
            has_output: false,
            is_error: false,
            collapsed: false,
            excluded: false,
            drift_kind: None,
            error: None,
            error_at: 0,
        }
    }

    fn block_id(seq: u64) -> BlockId {
        BlockId::new(
            kaijutsu_types::ContextId::from_bytes([1; 16]),
            kaijutsu_types::PrincipalId::from_bytes([2; 16]),
            seq,
        )
    }

    fn bottom(inputs: &BorderInputs, ctx: &BorderContext, has_result: bool) -> Option<String> {
        compute_border_style(inputs, &Theme::default(), ctx, has_result, 14.0)
            .and_then(|s| s.bottom_label)
    }

    #[test]
    fn settled_tool_call_keeps_configured_alpha() {
        let mut theme = Theme::default();
        theme.block_border_tool_call = Color::srgba(0.9, 0.1, 0.3, 0.12);
        let call = call_inputs(block_id(1), Status::Done);
        let style = compute_border_style(&call, &theme, &BorderContext::default(), true, 14.0).unwrap();
        assert_eq!(style.color, theme.block_border_tool_call);
        assert_eq!(style.kind, BorderKind::TopAccent);
        assert_eq!(style.animation, BorderAnimation::None);
    }

    #[test]
    fn tool_results_use_configured_color_and_errors_keep_error_style() {
        let mut theme = Theme::default();
        theme.block_border_tool_call = Color::srgba(0.9, 0.1, 0.3, 0.12);
        theme.block_border_tool_result = Color::srgba(0.2, 0.4, 0.8, 0.08);
        theme.block_border_error = Color::srgba(0.8, 0.1, 0.1, 0.3);
        let mut result = call_inputs(block_id(2), Status::Done);
        result.kind = BlockKind::ToolResult;
        for paired in [false, true] {
            result.tool_call_id = paired.then(|| block_id(1));
            let style = compute_border_style(&result, &theme, &BorderContext::default(), false, 14.0).unwrap();
            assert_eq!(style.color, theme.block_border_tool_result);
            assert_eq!(style.kind, BorderKind::None);
            assert_eq!(style.animation, BorderAnimation::None);
            result.is_error = true;
            let style = compute_border_style(&result, &theme, &BorderContext::default(), false, 14.0).unwrap();
            assert_eq!(style.color, theme.block_border_error);
            assert_eq!(style.animation, BorderAnimation::None);
            result.is_error = false;
        }
    }

    #[test]
    fn focus_makes_a_strokeless_result_visible_without_reflow() {
        let theme = Theme::default();
        let mut result = call_inputs(block_id(2), Status::Done);
        result.kind = BlockKind::ToolResult;
        let style = compute_border_style(&result, &theme, &BorderContext::default(), false, 14.0).unwrap();
        let focused = apply_focus_style(Some(style.clone()), true, &theme).unwrap();
        assert_eq!(focused.kind, BorderKind::TopAccent);
        assert_eq!(focused.padding, style.padding);
        assert_eq!(focused.bottom_label, style.bottom_label);
    }

    #[test]
    fn empty_waiting_result_keeps_its_caption() {
        let theme = Theme::default();
        let mut result = call_inputs(block_id(2), Status::Waiting);
        result.kind = BlockKind::ToolResult;
        result.tool_call_id = Some(block_id(1));
        result.content_empty = true;
        assert!(!result.has_output && !result.is_error);
        let style = compute_border_style(&result, &theme, &BorderContext::default(), true, 14.0)
            .expect("a waiting result must keep its caption even without output");
        assert_eq!(style.bottom_label.as_deref(), Some("waiting"));
        assert_eq!(style.color, theme.warning);
    }

    #[test]
    fn waiting_error_result_is_amber_and_does_not_pulse() {
        let theme = Theme::default();
        let mut result = call_inputs(block_id(2), Status::Waiting);
        result.kind = BlockKind::ToolResult;
        result.is_error = true;
        let style = compute_border_style(&result, &theme, &BorderContext::default(), false, 14.0).unwrap();
        assert_eq!(style.color, theme.warning);
        assert_eq!(style.animation, BorderAnimation::None);
        assert_eq!(style.bottom_label.as_deref(), Some("waiting"));
    }

    #[test]
    fn tool_call_caption_has_room_above_the_command() {
        let theme = Theme::default();
        let call = call_inputs(block_id(1), Status::Done);
        let style = compute_border_style(&call, &theme, &BorderContext::default(), false, 14.0).unwrap();
        assert!(style.padding.top >= theme.block_border_padding * 14.0 * 1.5);
    }

    #[test]
    fn exclusion_is_named_even_on_otherwise_borderless_text() {
        let mut block = call_inputs(block_id(8), Status::Done);
        block.kind = BlockKind::Text;
        let theme = Theme::default();
        let ctx = BorderContext::default();
        assert!(compute_border_style(&block, &theme, &ctx, false, 14.0).is_none());
        block.excluded = true;
        let style = compute_border_style(&block, &theme, &ctx, false, 14.0).unwrap();
        assert_eq!(style.top_label.as_deref(), Some("excluded"));
        assert_eq!(style.animation, BorderAnimation::None);
        block.kind = BlockKind::ToolCall;
        let style = compute_border_style(&block, &theme, &ctx, false, 14.0).unwrap();
        assert_eq!(style.top_label.as_deref(), Some("TOOL CALL · excluded"));
    }

    /// A call held on an ask names the ask; one with no known ask keeps the
    /// bare word, and a different call's ask is not borrowed.
    #[test]
    fn a_waiting_call_names_the_ask_that_holds_it() {
        let call = block_id(1);
        let mut ctx = BorderContext::default();
        ctx.waiting_on.insert(call, "01a04eb6".to_string());
        let held = call_inputs(call, Status::Waiting);
        assert_eq!(bottom(&held, &ctx, false).as_deref(), Some("waiting on ask 01a04eb6"));
        let other = call_inputs(block_id(2), Status::Waiting);
        assert_eq!(bottom(&other, &ctx, false).as_deref(), Some("waiting"));
        assert_eq!(bottom(&held, &BorderContext::default(), false).as_deref(), Some("waiting"));
        // The ask is only named while the call waits.
        let done = call_inputs(call, Status::Done);
        assert_eq!(bottom(&done, &ctx, false).as_deref(), Some("done"));
    }

    /// With a result below it the status moves to the result, which finds
    /// its ask through the call it pairs with.
    #[test]
    fn a_waiting_result_names_the_ask_of_its_call() {
        let call = block_id(1);
        let mut ctx = BorderContext::default();
        ctx.waiting_on.insert(call, "01a04eb6".to_string());
        let mut result = call_inputs(block_id(2), Status::Waiting);
        result.kind = BlockKind::ToolResult;
        result.tool_call_id = Some(call);
        result.content_empty = false;
        assert_eq!(bottom(&result, &ctx, true).as_deref(), Some("waiting on ask 01a04eb6"));
    }
}
