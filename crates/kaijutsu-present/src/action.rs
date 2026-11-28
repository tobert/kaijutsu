//! Discrete user actions shared across input devices and clients.
//!
//! Input dispatchers map raw input (keys, gamepad, MIDI, touch) to [`Action`];
//! domain systems handle the action rather than reading raw input.
//! Enable the `bevy` feature to derive `bevy_reflect::Reflect`.

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "bevy", derive(bevy_reflect::Reflect))]
pub enum Action {
    // Focus management
    CycleFocusForward,
    CycleFocusBackward,
    FocusCompose,
    SummonChat,
    /// Ctrl+Z: toggle between a root context and its live shell child.
    ToggleShellContext,
    /// Walk up one UI level (compose → conversation, dialog → cancel, well → room → conversation).
    PopLevel,
    OpenBoards,
    BoardPrevious,
    BoardNext,
    BoardConfirm,
    /// Visit Chomosuke's most recently active notes topic.
    BoardGuide,
    BoardScrollUp,
    BoardScrollDown,
    /// Context-dependent confirm/open (Enter).
    Activate,

    // Block navigation
    FocusNextBlock,
    FocusPrevBlock,
    FocusFirstBlock,
    FocusLastBlock,
    /// Fold or unfold the focused foldable block, or the newest foldable block.
    CollapseToggle,
    /// Jump to the most recent non-excluded `Status::Error` block.
    JumpToLatestError,
    /// Expand the focused diff block into `Screen::Diff`. No-ops on non-diffs.
    OpenDiffViewer,
    /// Yank the reader's block into vi registers and the system clipboard.
    YankBlock,

    // Scrolling
    /// Scroll by pixel delta (mouse wheel / analog stick).
    ScrollDelta(f32),
    HalfPageUp,
    HalfPageDown,
    /// Scroll to end and enable follow.
    ScrollToEnd,
    ScrollToTop,

    // Tiling
    FocusPaneLeft,
    FocusPaneDown,
    FocusPaneUp,
    FocusPaneRight,
    SplitVertical,
    SplitHorizontal,
    ClosePane,
    GrowPane,
    ShrinkPane,
    TogglePreviousPaneFocus,

    // Text editing
    Submit,
    Backspace,
    Delete,
    CursorLeft,
    CursorRight,
    CursorUp,
    CursorDown,
    CursorHome,
    CursorEnd,
    CursorWordLeft,
    CursorWordRight,
    /// Paste CLIPBOARD selection (Ctrl+C stays interrupt; see `docs/input.md`).
    Paste,
    /// Paste PRIMARY selection (X11/Wayland), falling back to CLIPBOARD off-Linux.
    PastePrimary,
    InsertNewline,

    // App (Global)
    ToggleBlockExcluded,
    Quit,
    Screenshot,
    DebugToggle,

    // Scene navigation (RoomNav / WellZoomed)
    StepNext,
    StepPrev,
    /// Move one detail level shallower (well: toward mouth / hero pose).
    LevelUp,
    /// Move one detail level deeper (well: toward throat).
    LevelDown,
    /// Jump to seat *n* of the focused ring (`0–9`).
    JumpSeat(usize),

    // Well verbs (fire-and-forget RPC on the selected context)
    Promote,
    Demote,
    Conclude,
    PauseToggle,
    Archive,
    /// Front door for past-the-horizon contexts (prototype placeholder).
    ActivateHorizon,
    ToggleLegend,

    // Ctrl+A prefix verbs (see `docs/input.md`)
    /// Switch to ring-0 (ACTIVE) seat *n*.
    SwitchToActiveSeat(usize),
    SwitchToPreviousContext,
    ActiveSeatStep(i32),
    /// Demote the current context one step and switch to MRU-previous.
    CloseAndDemoteContext,
    GoToWell,
    GoToHeroic,
    /// Open a board note for the selected Heroic performer.
    HeroicBoardNote,
    /// Toggle the spatial conversation view.
    ToggleNeo,
    ToggleConversationPanels,
    /// Switch between the Neo workbench and event history.
    NeoSwitchSection,
    /// Reveal the selected Neo record's source block in the transcript.
    NeoReveal,
    /// Re-fetch `theme.toml` over RPC for live tuning.
    ReloadTheme,
    /// Return to Conversation view from any scene or editor (keeps editor session alive).
    DetachToConversation,
    /// Deliver a literal Ctrl+A to the focused vi surface.
    SendLiteralPrefix,
    /// Open shell prefilled with `kj context rename `.
    PromptContextRename,
    /// Open shell prefilled with `kj context switch `.
    PromptContextSwitch,
    /// Open shell prefilled with `kj context rotate ` and follow the successor.
    PromptContextRotate,
    /// Put the unnamed vi register into the active compose surface.
    PutRegister,
    /// Toggle whether agents may fire actions over BRP (`kaijutsu/act`).
    ToggleAgentControl,
    /// Refuse an agent's pending request for BRP control.
    DenyAgentControl,
    /// Focus the conversation without scrolling.
    FocusConversation,
    /// Pin/unpin the quick-context overlay as a solid panel.
    HoldQuickContext,
    /// Release the pinned quick-context overlay without firing [`Action::PopLevel`]
    /// to context-blind consumers underneath.
    UnpinQuickContext,

    // Approval review (ask sheet and ledger ribbon)
    AskAllowOnce,
    AskAllowAlways,
    /// Deny an ask (bare `d` only, distinct from `Ctrl+A d` detach).
    AskDeny,
    /// Dismiss the ask sheet without answering; separate from [`Action::PopLevel`]
    /// so it does not pop the underlying screen.
    AskAside,
    AskNext,
    AskPrev,
    OpenLedger,
    CloseLedger,
    /// Allow and remember exact text for the performing character.
    AskAllowCharacter,
    /// Allow and remember the command family for the performing character.
    AskAllowCharacterFamily,
    /// Escalate to the next reviewer (`kj ledger escalate <id>`).
    AskEscalate,
    /// Take over an ask as lineage root (`kj ledger escalate <id> --to <you>`).
    AskTakeOver,
    LedgerFilter,

    // Context interrupt
    /// Graduated Ctrl+C cancel: soft interrupt → hard interrupt → clear compose.
    /// `immediate` sets the starting mode; `handle_interrupt` escalates by press count.
    InterruptContext { immediate: bool },
}
