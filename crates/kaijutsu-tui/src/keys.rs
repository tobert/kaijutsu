//! Key events → intents, including the `Ctrl+A` prefix (`docs/input.md`).
//! Unimplemented chords report in the status line rather than being swallowed.
//! Pure: no clock, no terminal.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// What a keystroke asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Nothing to do, and nothing to say about it.
    Ignored,
    /// `Ctrl+A <digit>` — switch to that position on the rank, ring 0 then
    /// ring 1, the digits the status line shows.
    SwitchSeat(usize),
    /// `Ctrl+A c` — switch to this person's root console.
    SwitchConsole,
    /// `Ctrl+A Ctrl+A` — toggle to the previous context.
    LastContext,
    /// `Ctrl+A n` / `Ctrl+A p` — the next or previous seat on the rank,
    /// wrapping, screen's next/previous window.
    StepSeat(isize),
    /// `Ctrl+A q` — close and demote: `kj context demote` on the context on
    /// screen, then back to the previous context (`docs/input.md`, "The
    /// prefix table").
    CloseAndDemote,
    /// `Ctrl+A ]` — put the unnamed vi register into the draft, as `p`
    /// does. tmux's `paste-buffer` key; copy mode's yank fills the register.
    Paste,
    /// `Ctrl+C` — the caller decides whether this is the second press.
    Interrupt,
    /// A key for compose's `VimMachine`, which owns both the draft and the
    /// `:` bar. The event rides through undecoded because modalkit reads it
    /// directly (`kaijutsu-editor` drives modalkit on
    /// `crossterm::event::KeyEvent`) and because what `Enter` or `Esc` means
    /// depends on the vi mode, which this module deliberately does not know.
    InputKey(KeyEvent),
    /// `Ctrl+Z` — open the active context's kernel kaish REPL (`crate::repl`),
    /// or suspend the client when pressed inside the REPL.
    CtrlZ,
    /// `Ctrl+A r` / `A` / `'` — prefill the `:` bar up to the argument.
    PrefillKj(&'static str),
    /// Reserved chord not yet wired; carries a status-line notice.
    NotYet(&'static str),
    /// Unbound chord under the prefix.
    Unbound(KeyCode),
    /// The prefix was armed or cancelled; the legend line changed.
    LegendChanged,
    /// `Ctrl+A v` — open the diff viewer on the diff at or above the reader's line.
    OpenDiff,
    /// `Ctrl+A s` — open the ABC sheet music score viewer on the score at or
    /// above the reader's line, the newest on the live tail.
    OpenScore,
    /// `Ctrl+A l` — open the ledger view.
    OpenLedger,
    /// Bare `Tab` (triggers `kj` subcommand completion or passes through to compose).
    Tab,
    /// `Ctrl+A "` / `Ctrl+A w` — open or close the full-screen context browser.
    TogglePicker,
    /// `Ctrl+A b` — open or close the full-screen message board browser.
    ToggleBoards,
    /// `Ctrl+A m` — open or close the full-screen live music / stage surface.
    ToggleStage,
    /// `Ctrl+A t` — open or close the full-screen Context Diagnostics / trace log.
    ToggleDiagnostics,
    /// `Ctrl+A [` — enter copy mode without moving the view.
    CopyMode,
    /// `Ctrl+O` — toggle the fold at or above the reader's line without snapping.
    ToggleFold,
}

/// A short name for a key, for the `Ctrl+A <key> is not bound` notice
/// ([`Intent::Unbound`]). Plain chars print themselves; everything else
/// prints its `Debug` name, which is already the word a player would type
/// looking for it (`Backspace`, `PageUp`).
pub fn key_label(code: KeyCode) -> String {
    match code {
        KeyCode::Char(c) => c.to_string(),
        other => format!("{other:?}"),
    }
}

/// The prefix state machine.
#[derive(Debug, Default, Clone, Copy)]
pub struct Keys {
    armed: bool,
}

impl Keys {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `Ctrl+A` is pending, which is when the legend replaces the
    /// status line.
    pub fn armed(&self) -> bool {
        self.armed
    }

    /// Whether this key belongs to the `Ctrl+A` prefix so copy mode doesn't
    /// snap to the tail before a seat-switch chord can run.
    pub fn claims(&self, key: &KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.armed
            || (key.code == KeyCode::Char('a') && key.modifiers.contains(KeyModifiers::CONTROL))
    }

    /// Whether this key is `Ctrl+O`, the fold toggle. The scrolled
    /// transcript asks before it claims a key, as it does for the prefix:
    /// the toggle acts where the reader is and must not snap them to the
    /// tail. It is not in [`Self::claims`], so the full-screen editor and
    /// the overlays keep their own `Ctrl+O`.
    pub fn toggles_fold(key: &KeyEvent) -> bool {
        key.kind != KeyEventKind::Release
            && key.code == KeyCode::Char('o')
            && key.modifiers.contains(KeyModifiers::CONTROL)
    }

    /// Interpret one key event.
    pub fn interpret(&mut self, key: KeyEvent) -> Intent {
        // Release events arrive only where the terminal negotiated the
        // enhanced keyboard protocol; acting on both edges would double
        // every keystroke.
        if key.kind == KeyEventKind::Release {
            return Intent::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if self.armed {
            self.armed = false;
            return match key.code {
                KeyCode::Char('a') if ctrl => Intent::LastContext,
                // Screen's own `C-a a`: a bare `a` (no ctrl) after the
                // prefix sends the prefix key itself into the draft as
                // ordinary input, so it rides the same `InputKey` path any
                // other keystroke does.
                KeyCode::Char('a') => Intent::InputKey(KeyEvent::new(
                    KeyCode::Char('a'),
                    KeyModifiers::CONTROL,
                )),
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    Intent::SwitchSeat(c as usize - '0' as usize)
                }
                KeyCode::Char('c') if key.modifiers.is_empty() => Intent::SwitchConsole,
                KeyCode::Char('"') | KeyCode::Char('w') => Intent::TogglePicker,
                KeyCode::Char('b') => Intent::ToggleBoards,
                KeyCode::Char('m') => Intent::ToggleStage,
                KeyCode::Char('t') => Intent::ToggleDiagnostics,
                KeyCode::Char('l') => Intent::OpenLedger,
                KeyCode::Char('v') => Intent::OpenDiff,
                KeyCode::Char('s') => Intent::OpenScore,
                KeyCode::Char('[') => Intent::CopyMode,
                KeyCode::Char(']') => Intent::Paste,
                KeyCode::Char('n') => Intent::StepSeat(1),
                KeyCode::Char('p') => Intent::StepSeat(-1),
                KeyCode::Char('\'') => Intent::PrefillKj("kj context switch "),
                KeyCode::Char('A') => Intent::PrefillKj("kj context rename "),
                KeyCode::Char('r') => Intent::PrefillKj("kj context rotate "),
                KeyCode::Char('q') => Intent::CloseAndDemote,
                // Reserved chords (`docs/input.md`).
                KeyCode::Char('d') => Intent::NotYet("Ctrl+A d will detach; not built yet"),
                KeyCode::Char('k') => Intent::NotYet("Ctrl+A k opens the heroic view; not built yet"),
                KeyCode::Esc => Intent::LegendChanged,
                _ => Intent::Unbound(key.code),
            };
        }

        match key.code {
            KeyCode::Char('a') if ctrl => {
                self.armed = true;
                Intent::LegendChanged
            }
            KeyCode::Char('c') if ctrl => Intent::Interrupt,
            KeyCode::Char('z') if ctrl => Intent::CtrlZ,
            // `Ctrl+O` toggles folds (gives up vim jump-back in the draft).
            KeyCode::Char('o') if ctrl => Intent::ToggleFold,
            // Everything else belongs to the input region. Control chords go
            // too: `<C-w>` and `<C-r>` are vi keys, and the ones this client
            // reserves are already claimed above.
            // Bare `Tab` is completion when the `:` bar holds `kj ` and a
            // partial verb, and compose text otherwise; `run.rs` decides,
            // this module cannot.
            KeyCode::Tab if !ctrl => Intent::Tab,
            _ => Intent::InputKey(key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// An unclaimed key reaches the input region undecoded: the compose
    /// `VimMachine` is what decides whether `h` is text or a motion.
    #[test]
    fn an_unclaimed_key_reaches_the_input_region() {
        let mut keys = Keys::new();
        for code in [KeyCode::Char('h'), KeyCode::Backspace, KeyCode::Enter, KeyCode::Esc] {
            assert_eq!(keys.interpret(press(code)), Intent::InputKey(press(code)));
        }
        let chord = ctrl('w');
        assert_eq!(keys.interpret(chord), Intent::InputKey(chord), "vi keeps its ctrl chords");
    }

    #[test]
    fn ctrl_a_arms_the_prefix_and_digits_pick_a_seat() {
        let mut keys = Keys::new();
        assert_eq!(keys.interpret(ctrl('a')), Intent::LegendChanged);
        assert!(keys.armed());
        assert_eq!(keys.interpret(press(KeyCode::Char('3'))), Intent::SwitchSeat(3));
        assert!(!keys.armed(), "the prefix disarms after one chord");
    }

    #[test]
    fn ctrl_a_bare_c_switches_to_the_root_console() {
        let mut keys = Keys::new();
        let c = press(KeyCode::Char('c'));
        assert_eq!(keys.interpret(ctrl('a')), Intent::LegendChanged);
        assert!(keys.claims(&c));
        assert_eq!(keys.interpret(c), Intent::SwitchConsole);
        assert!(!keys.armed());
    }

    #[test]
    fn console_chord_leaves_vi_c_and_ctrl_c_distinct() {
        let mut keys = Keys::new();
        let c = press(KeyCode::Char('c'));
        assert!(!keys.claims(&c));
        assert_eq!(keys.interpret(c), Intent::InputKey(c));
        assert_eq!(keys.interpret(ctrl('c')), Intent::Interrupt);
        assert_eq!(keys.interpret(ctrl('a')), Intent::LegendChanged);
        assert_eq!(keys.interpret(ctrl('c')), Intent::Unbound(KeyCode::Char('c')));
        assert!(!keys.armed());
    }

    #[test]
    fn ctrl_a_close_bracket_pastes() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char(']'))), Intent::Paste);
    }

    #[test]
    fn ctrl_a_s_opens_score_viewer() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('s'))), Intent::OpenScore);
    }

    #[test]
    fn ctrl_a_m_toggles_stage() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('m'))), Intent::ToggleStage);
    }

    #[test]
    fn ctrl_a_t_toggles_diagnostics() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('t'))), Intent::ToggleDiagnostics);
        assert!(!keys.armed());
    }

    #[test]
    fn ctrl_a_n_and_p_step_the_rank() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('n'))), Intent::StepSeat(1));
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('p'))), Intent::StepSeat(-1));
    }

    #[test]
    fn ctrl_a_ctrl_a_toggles_to_the_previous_context() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(ctrl('a')), Intent::LastContext);
    }

    #[test]
    fn an_armed_digit_is_never_compose_text() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_ne!(
            keys.interpret(press(KeyCode::Char('0'))),
            Intent::InputKey(press(KeyCode::Char('0')))
        );
    }

    #[test]
    fn esc_cancels_the_prefix_without_firing_a_chord() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Esc)), Intent::LegendChanged);
        assert!(!keys.armed());
    }

    #[test]
    fn ctrl_a_quote_opens_the_picker() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('"'))), Intent::TogglePicker);
    }


    /// The event loop handles a second press during the REPL attach.
    #[test]
    fn ctrl_z_is_the_toggle_intent() {
        let mut keys = Keys::new();
        assert_eq!(keys.interpret(ctrl('z')), Intent::CtrlZ);
        assert!(!keys.armed());
    }

    #[test]
    fn ctrl_a_v_opens_the_diff_viewer() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('v'))), Intent::OpenDiff);
        assert!(!keys.armed());
    }

    /// The three prefilled-`kj` chords (`docs/input.md`, "The prefix
    /// table"): each opens the `:` bar typed up to its argument.
    #[test]
    fn the_prompt_chords_prefill_the_colon_bar() {
        for (c, body) in [
            ('r', "kj context rotate "),
            ('A', "kj context rename "),
            ('\'', "kj context switch "),
        ] {
            let mut keys = Keys::new();
            keys.interpret(ctrl('a'));
            assert_eq!(keys.interpret(press(KeyCode::Char(c))), Intent::PrefillKj(body));
            assert!(!keys.armed());
        }
    }

    #[test]
    fn ctrl_a_l_opens_the_ledger() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('l'))), Intent::OpenLedger);
    }

    /// tmux copy-mode chord (`Ctrl+A [`).
    #[test]
    fn ctrl_a_bracket_leaves_the_live_tail() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('['))), Intent::CopyMode);
        assert!(!keys.armed());
    }

    #[test]
    fn bare_tab_is_never_swallowed() {
        let mut keys = Keys::new();
        assert_eq!(keys.interpret(press(KeyCode::Tab)), Intent::Tab);
    }

    /// `Ctrl+O` toggles folds before compose sees it.
    #[test]
    fn ctrl_o_toggles_a_fold_before_compose_sees_it() {
        let mut keys = Keys::new();
        assert_eq!(keys.interpret(ctrl('o')), Intent::ToggleFold);
        assert!(Keys::toggles_fold(&ctrl('o')));
        assert!(!Keys::toggles_fold(&press(KeyCode::Char('o'))), "a bare o is vi's open-line");
        assert!(!keys.claims(&ctrl('o')), "the toggle is not the prefix's: the editor keeps its Ctrl+O");
    }

    #[test]
    fn ctrl_c_is_an_interrupt_the_caller_times() {
        let mut keys = Keys::new();
        assert_eq!(keys.interpret(ctrl('c')), Intent::Interrupt);
    }

    #[test]
    fn a_release_event_does_nothing() {
        let mut keys = Keys::new();
        let mut ev = press(KeyCode::Char('x'));
        ev.kind = KeyEventKind::Release;
        assert_eq!(keys.interpret(ev), Intent::Ignored);
    }

    /// The scrolled transcript asks before it claims a key, and the prefix
    /// is never its. Both halves of the chord are claimed — the `Ctrl+A`
    /// that arms and the key that follows — so a switch leaves the reader's
    /// place where it was (`run::act`).
    #[test]
    fn the_prefix_is_claimed_from_the_scrolled_transcript_both_halves() {
        let mut keys = Keys::new();
        assert!(keys.claims(&ctrl('a')), "the prefix itself");
        assert!(!keys.claims(&press(KeyCode::Char('j'))), "a vi motion is the transcript's");
        assert!(!keys.claims(&press(KeyCode::Esc)), "Esc leaves copy mode");

        keys.interpret(ctrl('a'));
        assert!(keys.claims(&press(KeyCode::Char('1'))), "a seat digit under the armed prefix");
        assert!(keys.claims(&press(KeyCode::Esc)), "Esc cancels the armed prefix");
        assert!(keys.claims(&press(KeyCode::Char('j'))), "everything, while armed");
    }

    /// `Ctrl+A a` sends a literal `Ctrl+A` to the draft — screen's own
    /// `C-a a` — by handing back the same key the prefix itself would have
    /// been, so it rides the ordinary `InputKey` path into compose.
    #[test]
    fn ctrl_a_a_sends_a_literal_ctrl_a_to_the_draft() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('a'))), Intent::InputKey(ctrl('a')));
        assert!(!keys.armed());
    }

    /// An armed chord nothing binds names the key it saw and disarms, so the
    /// next key is never eaten silently.
    #[test]
    fn an_unbound_chord_names_the_key_and_disarms() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(keys.interpret(press(KeyCode::Char('x'))), Intent::Unbound(KeyCode::Char('x')));
        assert!(!keys.armed());
    }

    /// Unimplemented chords from `docs/input.md` report their planned action.
    #[test]
    fn a_later_lane_chord_names_its_future_meaning() {
        let mut keys = Keys::new();
        keys.interpret(ctrl('a'));
        assert_eq!(
            keys.interpret(press(KeyCode::Char('d'))),
            Intent::NotYet("Ctrl+A d will detach; not built yet")
        );
        keys.interpret(ctrl('a'));
        assert_eq!(
            keys.interpret(press(KeyCode::Char('k'))),
            Intent::NotYet("Ctrl+A k opens the heroic view; not built yet")
        );
    }

    #[test]
    fn key_label_names_a_char_and_a_named_key() {
        assert_eq!(key_label(KeyCode::Char('x')), "x");
        assert_eq!(key_label(KeyCode::Backspace), "Backspace");
        assert_eq!(key_label(KeyCode::PageUp), "PageUp");
    }

    #[test]
    fn a_released_prefix_is_claimed_by_nobody() {
        let keys = Keys::new();
        let mut ev = ctrl('a');
        ev.kind = KeyEventKind::Release;
        assert!(!keys.claims(&ev));
    }
}
