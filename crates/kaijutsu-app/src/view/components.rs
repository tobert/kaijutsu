//! Cell components for Bevy ECS.
//!
//! Cells are the fundamental content primitive in Kaijutsu. Each cell contains
//! structured content blocks (text, thinking, tool use/results) managed by the block store.

use std::collections::HashMap;

use bevy::prelude::*;

// Re-export vocabulary types for convenience
pub use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, DriftKind, Role, Status};
pub use kaijutsu_types::{ContextId, PrincipalId};

use crate::view::render_store::{ContextFolds, RenderBlockStore, RenderStoreError};

/// Authenticated principal for this connection (`None` until `whoami` completes).
#[derive(Resource)]
pub struct SessionPrincipal(pub Option<PrincipalId>);

impl Default for SessionPrincipal {
    fn default() -> Self {
        Self(None)
    }
}

/// Component linking a cell to a conversation.
///
/// When attached to a cell (like MainCell), the cell's content
/// is synced with the conversation's document in DocumentCache.
#[derive(Component, Debug, Clone, Reflect)]
#[reflect(Component)]
pub struct ViewingConversation {
    /// Context ID of the conversation this cell is viewing.
    #[reflect(ignore)]
    pub conversation_id: ContextId,
    /// Last sync version to detect changes.
    pub last_sync_version: u64,
    /// Authenticated principal used to classify local drafts in this render.
    #[reflect(ignore)]
    pub principal_id: Option<PrincipalId>,
}

/// Text editor state for a cell (backed by `RenderBlockStore`, not reflectable).
#[derive(Component)]
pub struct CellEditor {
    /// Block store - local render buffer.
    pub store: RenderBlockStore,
    /// The viewer's folds, per context, so a fold outlives a switch to
    /// another context and back.
    folds: HashMap<ContextId, ContextFolds>,
}

impl Default for CellEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl CellEditor {
    /// Create a new editor with a random agent ID.
    pub fn new() -> Self {
        Self {
            store: RenderBlockStore::new(ContextId::new(), PrincipalId::new()),
            folds: HashMap::new(),
        }
    }

    /// Replace the store with one built from `snapshots` (one context's
    /// blocks in document order), folded by this viewer's folds for that
    /// context — see [`RenderBlockStore::rebuild`]. On error the old store
    /// stays in place.
    pub fn rebuild_from<'a>(
        &mut self,
        context_id: ContextId,
        principal_id: PrincipalId,
        snapshots: impl IntoIterator<Item = &'a BlockSnapshot>,
        skip: impl FnMut(&BlockSnapshot) -> bool,
        held: Option<BlockId>,
    ) -> Result<(), RenderStoreError> {
        let folds = self.folds.entry(context_id).or_default();
        self.store =
            RenderBlockStore::rebuild(context_id, principal_id, snapshots, skip, folds, held)?;
        Ok(())
    }

    /// Builder: set initial text content (creates a single text block).
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            let _ = self.store.insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                &text,
                Status::Done,
                ContentType::Plain,
            );
        }
        self
    }

    pub fn version(&self) -> u64 {
        self.store.version()
    }

    /// Changes when the store was replaced wholesale (context switch, re-hydrate).
    pub fn store_generation(&self) -> u64 {
        self.store.generation()
    }

    pub fn blocks(&self) -> Vec<BlockSnapshot> {
        self.store.blocks_ordered()
    }

    pub fn block_ids(&self) -> Vec<BlockId> {
        self.store.block_ids_ordered()
    }

    pub fn block_snapshot(&self, id: &BlockId) -> Option<BlockSnapshot> {
        self.store.get_block_snapshot(id)
    }

    pub fn toggle_fold(&mut self, block_id: &BlockId) -> Option<bool> {
        let folded = !self.store.get_block_snapshot(block_id)?.collapsed;
        self.store.set_collapsed(block_id, folded).ok()?;
        self.folds
            .entry(block_id.context_id)
            .or_default()
            .set(*block_id, folded);
        Some(folded)
    }
}

/// Focused block for j/k navigation and reply workflows.
#[derive(Resource, Default, Reflect)]
#[reflect(Resource)]
pub struct FocusTarget {
    #[reflect(ignore)]
    pub block_id: Option<BlockId>,
}

impl FocusTarget {
    pub fn is_block_focused(&self, block_id: &BlockId) -> bool {
        self.block_id.as_ref() == Some(block_id)
    }

    pub fn focus_block(&mut self, block_id: BlockId) {
        self.block_id = Some(block_id);
    }

    /// Block the reader is currently acting on (`docs/input.md`), or `None` when on the live tail.
    pub fn reader_block(
        &self,
        scroll: &ConversationScrollState,
        geometry: Option<&crate::view::geometry::ConversationGeometry>,
    ) -> Option<BlockId> {
        // Without row geometry nothing can be placed on screen: the focus
        // stands while scrolled away, and the tail is the reader otherwise.
        let Some(geometry) = geometry else {
            return if scroll.following { None } else { self.block_id };
        };
        let on_screen = self.block_id.filter(|id| {
            geometry.block_row(id).is_some_and(|row| {
                row.y_offset + row.height > scroll.offset
                    && row.y_offset < scroll.offset + scroll.visible_height
            })
        });
        if on_screen.is_some() || scroll.following {
            return on_screen;
        }
        geometry.block_at(scroll.offset)
    }
}

/// Marker for the focused pane's conversation content node.
#[derive(Component, Reflect)]
#[reflect(Component)]
pub struct ConversationContainer;

/// Input mode for the overlay — determines submit routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
pub enum InputMode {
    /// Chat prompt — submitted as a user message.
    #[default]
    Chat,
    /// Shell command — submitted as a kaish invocation.
    Shell,
}

/// One compose surface as drawn: the chat overlay, or the shell dock row.
///
/// A projection of the surface's `input::compose::ComposeBuffer`, rewritten
/// by `input::compose::systems::project_compose_overlays` whenever the
/// buffer moves. Nothing edits it directly; the text lives in the buffer
/// and, for chat, in the context's kernel draft.
#[derive(Component, Reflect, Default)]
#[reflect(Component)]
pub struct InputOverlay {
    /// The text drawn: the buffer, or the `/`·`?`·`:` bar's line while it
    /// is open.
    pub text: String,
    /// Cursor position within `text` (byte offset).
    pub cursor: usize,
    /// The visual-mode selection's first span as a byte range of `text`.
    pub selection: Option<(usize, usize)>,
    /// Current input mode (chat vs shell).
    pub mode: InputMode,
    /// Vim mode banner (e.g. "-- INSERT --"); `None` is normal mode.
    pub vim_mode: Option<String>,
}

impl InputOverlay {
    /// Check if the overlay is empty.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Check if current mode is shell.
    pub fn is_shell(&self) -> bool {
        matches!(self.mode, InputMode::Shell)
    }

    /// Build the display text (raw input, no mode prefix — mode is in the dock).
    pub fn display_text(&self) -> &str {
        &self.text
    }

    /// Byte offset of the cursor within display_text.
    pub fn display_cursor_offset(&self) -> usize {
        self.cursor
    }
}

/// Marker for the input overlay entity.
#[derive(Component)]
pub struct InputOverlayMarker;

/// Marker for the MSDF text surface child of InputOverlay.
#[derive(Component)]
pub struct MsdfOverlayText;

/// Cached cursor position computed during glyph layout.
///
/// Written by `build_overlay_glyphs`, read by `update_overlay_cursor`.
/// Avoids re-running Parley layout in the cursor rendering system.
#[derive(Component, Default)]
pub struct OverlayCursorGeometry {
    /// Cursor X position in content-box pixels (includes border padding).
    pub x: f64,
    /// Cursor Y position (top of beam) in content-box pixels.
    pub y: f64,
    /// Cursor beam height in pixels.
    pub height: f64,
    /// Last cursor byte offset used for geometry — lets the glyph system
    /// detect cursor-only changes without re-running Parley layout.
    pub last_cursor_offset: usize,
    /// Cursor shape kind, derived from the parent overlay's `vim_mode`.
    pub kind: crate::input::vim::CursorKind,
    /// Visual-mode selection rect (content-box pixels). Width=0 means
    /// no selection. Single-line scope; multi-line falls back to no
    /// rect for now.
    pub selection_x: f64,
    pub selection_y: f64,
    pub selection_width: f64,
    pub selection_height: f64,
    /// Selection byte range used to compute the selection rect — lets the
    /// glyph system detect selection-only changes without re-running layout.
    pub last_selection: Option<(usize, usize)>,
}

/// Marker for the main conversation view cell.
///
/// Carries no render state of its own: it holds the `CellEditor` (source of
/// truth for content) and the `ConversationGeometry` the surface path reads
/// (`view::surface`) — the "owner" entity every conversation-view system
/// reaches through `EditorEntities.main_cell`.
#[derive(Component, Reflect)]
#[reflect(Component)]
pub struct MainCell;

/// Message fired when a shell submission fails (e.g. disconnected).
///
/// Carries the line so it can be restored to the shell surface. A chat
/// submit needs no copy: the kernel keeps a draft whose submit failed, and
/// compose reads it back.
#[derive(Message, Clone)]
pub struct SubmitFailed {
    pub text: String,
    pub reason: String,
    pub context_id: ContextId,
    pub principal_id: PrincipalId,
}

/// Failed submissions retained until their original context and principal are
/// visible again. A delayed failure must never overwrite another context's
/// compose text.
#[derive(Resource, Default)]
pub struct PendingSubmitRecoveries(pub Vec<SubmitFailed>);

/// A proven connection identity replaced another while shell text was
/// typed. The submit handler moves that text into recoverable storage
/// before the new principal can run it. The chat draft is the kernel's,
/// kept per principal; compose loads the new principal's own.
#[derive(Resource, Default)]
pub struct PendingIdentityTransition(pub Option<(PrincipalId, Option<PrincipalId>)>);

/// Marker component for compose blocks in error state.
///
/// Inserted when a submit fails, drives a red border flash animation.
/// Removed automatically after the animation completes.
#[derive(Component)]
pub struct ComposeError {
    pub started: std::time::Instant,
}

/// Message requesting a context switch.
///
/// Emitted by context-switch affordances (gt/gT/Ctrl-^/click) and the
/// context strip widget. The `handle_context_switch` system processes
/// this to swap documents from the DocumentCache.
#[derive(Message, Clone, Debug)]
pub struct ContextSwitchRequested {
    /// The context to switch to.
    pub context_id: ContextId,
}

/// Resource tracking a pending context switch for cache-miss handling.
///
/// When a `ContextSwitchRequested` targets a context not yet in `DocumentCache`,
/// we spawn a new actor to join the context and store the target here.
/// Once `ContextJoined` arrives for the matching context, we auto-switch.
#[derive(Resource, Default)]
pub struct PendingContextSwitch(pub Option<ContextId>);

/// Resource tracking the conversation scroll position.
///
/// Implements terminal-style smooth scrolling:
/// - `offset` is the current rendered position
/// - `target_offset` is where we're scrolling toward
/// - `following` enables auto-tracking bottom during streaming
#[derive(Resource, Reflect)]
#[reflect(Resource)]
pub struct ConversationScrollState {
    /// Current scroll offset (pixels from top, 0 = at top).
    /// This is the rendered position, interpolated toward target_offset.
    pub offset: f32,
    /// Target scroll offset we're smoothly scrolling toward.
    pub target_offset: f32,
    /// Total content height (computed from all cells)
    pub content_height: f32,
    /// Visible height of the conversation area
    pub visible_height: f32,
    /// Follow mode: continuously track bottom during streaming.
    /// When true, target_offset auto-updates to max_offset each frame.
    /// Set to false when user manually scrolls up.
    pub following: bool,
    /// Set when new block entities are spawned this frame.
    /// Consumed by `apply_shaped_measurements` to compute the scroll anchor.
    pub new_blocks_added: bool,
    /// When new blocks are added, this holds the content height *before* the new
    /// blocks were measured. smooth_scroll uses min(max, anchor) so the viewport
    /// reveals new content from its start rather than jumping to its bottom.
    /// Cleared after one smooth_scroll consumption.
    pub pending_scroll_anchor: Option<f32>,
}

impl Default for ConversationScrollState {
    fn default() -> Self {
        Self {
            offset: 0.0,
            target_offset: 0.0,
            content_height: 0.0,
            visible_height: 600.0, // Will be updated by layout system
            following: true,       // Start in follow mode
            new_blocks_added: false,
            pending_scroll_anchor: None,
        }
    }
}

impl ConversationScrollState {
    pub(crate) fn reached_bottom(&self) -> bool {
        const EPS: f32 = 1.0;
        self.target_offset >= self.max_offset() - EPS
    }

    pub fn max_offset(&self) -> f32 {
        (self.content_height - self.visible_height).max(0.0)
    }

    fn clamp_to_bounds(&self, value: f32) -> f32 {
        value.clamp(0.0, self.max_offset())
    }

    pub fn clamp_target(&mut self) {
        self.target_offset = self.clamp_to_bounds(self.target_offset);
    }

    /// Scrolls `target_offset` by `delta` (`smooth_scroll` eases `offset`).
    /// Follow mode stays off once scrolled away until an explicit return or
    /// downward scroll reaching true bottom (`reached_bottom`).
    pub fn scroll_by(&mut self, delta: f32) {
        if delta < 0.0 {
            self.following = false;
        }

        self.target_offset += delta;
        self.clamp_target();

        if delta > 0.0 && self.reached_bottom() {
            self.following = true;
            self.clear_stale_scroll_anchor();
        }
    }

    pub fn scroll_to_end(&mut self) {
        self.target_offset = self.max_offset();
        self.following = true;
        self.clear_stale_scroll_anchor();
    }

    pub fn start_following(&mut self) {
        self.following = true;
        self.clear_stale_scroll_anchor();
    }

    /// Clears anchors left over from blocks added while scrolled away.
    fn clear_stale_scroll_anchor(&mut self) {
        self.pending_scroll_anchor = None;
    }
}

/// Transient error queue for context-free RPC/config failures (rendered as dock toasts).
#[derive(Resource, Default)]
pub struct GlobalErrorQueue {
    pub entries: std::collections::VecDeque<GlobalError>,
}

pub struct GlobalError {
    pub operation: String,
    pub message: String,
    pub created_at: f64,
    pub repeat_count: u32,
}

impl GlobalErrorQueue {
    /// Records an error, collapsing exact `(operation, message)` repeats into
    /// `repeat_count` so reconnect storms don't evict earlier distinct errors
    /// (5-slot FIFO).
    pub fn push(&mut self, operation: impl Into<String>, message: impl Into<String>, time: f64) {
        let operation = operation.into();
        let message = message.into();

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.operation == operation && e.message == message)
        {
            existing.repeat_count = existing.repeat_count.saturating_add(1);
            existing.created_at = time;
            return;
        }

        self.entries.push_back(GlobalError {
            operation,
            message,
            created_at: time,
            repeat_count: 1,
        });
        // Keep at most 5 visible DISTINCT errors.
        while self.entries.len() > 5 {
            self.entries.pop_front();
        }
    }

    /// Remove errors older than `max_age_secs`.
    pub fn gc(&mut self, now: f64, max_age_secs: f64) {
        self.entries.retain(|e| now - e.created_at < max_age_secs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three blocks stacked in a geometry, the viewport placed over `shown`.
    fn reader_fixture(shown: usize, following: bool) -> (Vec<BlockId>, ConversationScrollState, crate::view::geometry::ConversationGeometry) {
        use crate::view::geometry::{ConversationGeometry, EstimateParams, RowSeed};
        use kaijutsu_types::{BlockKind, ContextId, PrincipalId, Role};

        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let ids: Vec<BlockId> = (1..=3).map(|seq| BlockId::new(ctx, principal, seq)).collect();
        let mut geom = ConversationGeometry::default();
        geom.reconcile(
            &ids,
            |_| {
                Some(RowSeed {
                    text_len: 10,
                    newline_count: 0,
                    role: Role::User,
                    kind: BlockKind::Text,
                    collapsed: false,
                    parent_id: None,
                })
            },
            &EstimateParams::default(),
            1,
        );
        geom.recompute_offsets();
        let row = geom.block_row(&ids[shown]).expect("row");
        let scroll = ConversationScrollState {
            offset: row.y_offset,
            visible_height: row.height,
            following,
            ..Default::default()
        };
        (ids, scroll, geom)
    }

    #[test]
    fn no_focus_following_the_tail_means_the_reader_is_on_the_tail() {
        let (_, scroll, geom) = reader_fixture(2, true);
        assert_eq!(FocusTarget::default().reader_block(&scroll, Some(&geom)), None);
        assert_eq!(FocusTarget::default().reader_block(&scroll, None), None);
    }

    #[test]
    fn without_geometry_the_focus_stands_only_off_the_tail() {
        let (ids, scroll, _) = reader_fixture(2, false);
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[0]);
        assert_eq!(focus.reader_block(&scroll, None), Some(ids[0]));
    }

    #[test]
    fn scrolled_away_a_focus_on_screen_is_the_readers() {
        let (ids, scroll, geom) = reader_fixture(2, false);
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[2]);
        assert_eq!(focus.reader_block(&scroll, Some(&geom)), Some(ids[2]));
    }

    #[test]
    fn scrolled_away_a_focus_off_screen_gives_the_viewports_top_block() {
        let (ids, scroll, geom) = reader_fixture(2, false);
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[0]);
        assert_eq!(focus.reader_block(&scroll, Some(&geom)), Some(ids[2]));
        // With no focus the viewport is all there is to read.
        assert_eq!(
            FocusTarget::default().reader_block(&scroll, Some(&geom)),
            Some(ids[2])
        );
    }

    #[test]
    fn the_viewports_top_block_is_the_one_containing_its_top_edge() {
        let (ids, mut scroll, geom) = reader_fixture(1, false);
        // Half way into the middle block, a different block is focused.
        let row = geom.block_row(&ids[1]).expect("row");
        scroll.offset = row.y_offset + row.height / 2.0;
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[0]);
        assert_eq!(focus.reader_block(&scroll, Some(&geom)), Some(ids[1]));
    }

    #[test]
    fn following_the_tail_a_focus_scrolled_off_screen_is_stale() {
        let (ids, scroll, geom) = reader_fixture(2, true);
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[0]);
        assert_eq!(focus.reader_block(&scroll, Some(&geom)), None);
        // Nor does one the geometry does not know.
        assert_eq!(focus.reader_block(&scroll, None), None);
    }

    #[test]
    fn following_the_tail_a_focus_on_screen_is_the_readers() {
        let (ids, scroll, geom) = reader_fixture(2, true);
        let mut focus = FocusTarget::default();
        focus.focus_block(ids[2]);
        assert_eq!(focus.reader_block(&scroll, Some(&geom)), Some(ids[2]));
    }

    fn scroll_state(
        content_height: f32,
        visible_height: f32,
        target_offset: f32,
    ) -> ConversationScrollState {
        ConversationScrollState {
            offset: target_offset,
            target_offset,
            content_height,
            visible_height,
            following: false,
            new_blocks_added: false,
            pending_scroll_anchor: None,
        }
    }

    #[test]
    fn test_reached_bottom_at_max() {
        let state = scroll_state(1000.0, 400.0, 600.0);
        assert!(state.reached_bottom());
    }

    #[test]
    fn test_reached_bottom_within_the_1px_threshold() {
        // max_offset=600, target=599.5 → 600-599.5=0.5 < 1.0
        let state = scroll_state(1000.0, 400.0, 599.5);
        assert!(state.reached_bottom());
    }

    #[test]
    fn test_reached_bottom_outside_the_1px_threshold() {
        // max_offset=600, target=598.9 → 600-598.9=1.1 > 1.0
        let state = scroll_state(1000.0, 400.0, 598.9);
        assert!(!state.reached_bottom());
    }

    #[test]
    fn test_max_offset_content_smaller_than_visible() {
        let state = scroll_state(200.0, 400.0, 0.0);
        assert_eq!(state.max_offset(), 0.0);
    }

    #[test]
    fn test_scroll_by_negative_disables_following() {
        let mut state = scroll_state(1000.0, 400.0, 600.0);
        state.following = true;
        // Scroll up far enough to be outside the 50px threshold
        state.scroll_by(-100.0);
        assert!(!state.following);
    }

    #[test]
    fn test_scroll_by_small_up_near_bottom_still_disables_following() {
        let mut state = scroll_state(1000.0, 400.0, 600.0);
        state.following = true;
        state.scroll_by(-10.0);
        assert!(
            !state.following,
            "small upward scroll near the bottom must disable follow"
        );
        assert_eq!(state.target_offset, 590.0, "target moved up");
    }

    #[test]
    fn test_scroll_by_positive_to_bottom_re_enables_following() {
        let mut state = scroll_state(1000.0, 400.0, 590.0);
        state.following = false;
        state.scroll_by(100.0); // would go past max, gets clamped
        assert!(state.following);
        assert_eq!(state.target_offset, 600.0, "clamped to max");
    }

    #[test]
    fn test_scroll_by_positive_within_band_but_not_at_bottom_stays_off() {
        let mut state = scroll_state(1000.0, 400.0, 500.0);
        state.following = false;
        state.scroll_by(60.0);
        assert!(
            !state.following,
            "reaching only 40px from the bottom must not re-latch follow"
        );
        assert_eq!(state.target_offset, 560.0);
    }

    #[test]
    fn test_start_following_enables_follow_mode() {
        let mut state = scroll_state(1000.0, 400.0, 300.0);
        assert!(!state.following);
        state.start_following();
        assert!(state.following);
    }

    #[test]
    fn test_scroll_to_end_sets_target_and_following() {
        let mut state = scroll_state(1000.0, 400.0, 0.0);
        state.scroll_to_end();
        assert_eq!(state.target_offset, 600.0);
        assert!(state.following);
    }

    #[test]
    fn test_scroll_to_end_clears_a_stale_pending_scroll_anchor() {
        let mut state = scroll_state(1000.0, 400.0, 0.0);
        state.pending_scroll_anchor = Some(123.0); // stale: set while not following
        state.scroll_to_end();
        assert_eq!(
            state.pending_scroll_anchor, None,
            "an explicit return to bottom must not honor a leftover anchor"
        );
    }

    #[test]
    fn test_start_following_clears_a_stale_pending_scroll_anchor() {
        let mut state = scroll_state(1000.0, 400.0, 300.0);
        state.pending_scroll_anchor = Some(456.0);
        state.start_following();
        assert_eq!(state.pending_scroll_anchor, None);
    }

    #[test]
    fn test_scroll_by_relatch_clears_a_stale_pending_scroll_anchor() {
        let mut state = scroll_state(1000.0, 400.0, 590.0); // max=600, near bottom
        state.pending_scroll_anchor = Some(789.0);
        state.following = false;
        state.scroll_by(100.0); // clamps to max_offset -> re-latches follow
        assert!(state.following);
        assert_eq!(state.pending_scroll_anchor, None);
    }

    // ------------------------------------------------------------------
    // GlobalErrorQueue — the dock HUD's data source for context-free errors
    // ------------------------------------------------------------------

    #[test]
    fn global_error_queue_starts_empty() {
        let queue = GlobalErrorQueue::default();
        assert!(queue.entries.is_empty());
    }

    #[test]
    fn global_error_queue_push_records_operation_message_and_time() {
        let mut queue = GlobalErrorQueue::default();
        queue.push("config", "theme.toml: bad TOML", 10.0);
        assert_eq!(queue.entries.len(), 1);
        let entry = &queue.entries[0];
        assert_eq!(entry.operation, "config");
        assert_eq!(entry.message, "theme.toml: bad TOML");
        assert_eq!(entry.created_at, 10.0);
        assert_eq!(entry.repeat_count, 1);
    }

    #[test]
    fn global_error_queue_caps_at_five_dropping_oldest() {
        let mut queue = GlobalErrorQueue::default();
        for i in 0..8 {
            queue.push("op", format!("error {i}"), i as f64);
        }
        assert_eq!(queue.entries.len(), 5);
        // Oldest three (0, 1, 2) were evicted; 3..=7 remain, in order.
        let messages: Vec<&str> = queue.entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, vec!["error 3", "error 4", "error 5", "error 6", "error 7"]);
    }

    #[test]
    fn global_error_queue_exact_repeat_bumps_count_instead_of_new_slot() {
        let mut queue = GlobalErrorQueue::default();
        queue.push("ssh", "no SSH agent", 0.0);
        queue.push("ssh", "no SSH agent", 1.0);
        queue.push("ssh", "no SSH agent", 2.0);

        assert_eq!(queue.entries.len(), 1, "identical repeats must not consume new slots");
        let entry = &queue.entries[0];
        assert_eq!(entry.repeat_count, 3);
        // Recency refreshes to the latest occurrence, so a still-recurring
        // problem doesn't quietly age out between retries.
        assert_eq!(entry.created_at, 2.0);
    }

    #[test]
    fn global_error_queue_reconnect_storm_of_identical_errors_does_not_evict_a_distinct_earlier_one() {
        let mut queue = GlobalErrorQueue::default();
        queue.push("config", "theme.toml: bad TOML", 0.0);
        for i in 1..20 {
            queue.push("ssh", "no SSH agent", i as f64);
        }

        let messages: Vec<&str> = queue.entries.iter().map(|e| e.message.as_str()).collect();
        assert!(
            messages.contains(&"theme.toml: bad TOML"),
            "the distinct earlier error must still be present, got {messages:?}"
        );
        assert_eq!(queue.entries.len(), 2, "one distinct slot + one deduped repeat slot");
        let ssh_entry = queue.entries.iter().find(|e| e.operation == "ssh").unwrap();
        assert_eq!(ssh_entry.repeat_count, 19);
    }

    #[test]
    fn global_error_queue_distinct_burst_still_evicts_oldest_once_slots_are_full() {
        // A cascade of genuinely DISTINCT errors (not a repeat storm) still
        // follows plain FIFO once all 5 slots are in use — dedup only
        // protects against IDENTICAL repeats, not an unrelated cascade.
        let mut queue = GlobalErrorQueue::default();
        for i in 0..6 {
            queue.push("op", format!("distinct {i}"), i as f64);
        }
        assert_eq!(queue.entries.len(), 5);
        assert!(!queue.entries.iter().any(|e| e.message == "distinct 0"));
    }

    #[test]
    fn global_error_queue_gc_drops_entries_older_than_max_age() {
        let mut queue = GlobalErrorQueue::default();
        queue.push("op", "old", 0.0);
        queue.push("op", "recent", 8.0);
        // now = 10.0, max_age = 10.0 -> "old" (age 10.0) is not < 10.0, gone;
        // "recent" (age 2.0) survives.
        queue.gc(10.0, 10.0);
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.entries[0].message, "recent");
    }

    #[test]
    fn global_error_queue_gc_empties_out_once_everything_ages_past_max() {
        // The "aged out" end state the HUD badge relies on: once GC has run
        // long enough past every entry, the queue is fully empty again —
        // not just thinned.
        let mut queue = GlobalErrorQueue::default();
        queue.push("op", "a", 0.0);
        queue.push("op", "b", 1.0);
        queue.gc(100.0, 10.0);
        assert!(queue.entries.is_empty());
    }
}
