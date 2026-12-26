//! Drawing a frame, and the beat timer that wakes the loop for the next
//! onset.

use std::io::{self, Stdout};
use std::time::Instant;

use anyhow::{Context, Result};
use crossterm::terminal::{

    BeginSynchronizedUpdate, EndSynchronizedUpdate,
};
use kaijutsu_audio::RefDisposition;
use kaijutsu_types::ContextId;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::App;
use crate::compose::CursorShape;
use crate::picker::{self};
use crate::render;

use crate::editor::{self, ScreenMode};

use super::terminal::{TermLock, set_cursor_shape, set_title, wanted_cursor_shape, wanted_title};

/// What the terminal was last told beyond the frame itself.
#[derive(Default)]
pub(super) struct Presented {
    /// The cursor shape last sent; `None` until the first frame and again
    /// after a suspend, since the host shell may have set its own.
    pub(super) cursor_shape: Option<CursorShape>,
    /// The window title last sent; `None` until the first context is on
    /// screen and again after a suspend, since the host shell titled the
    /// window while it had it.
    pub(super) title: Option<String>,
    /// The screen mode the last frame drew, so crossing between the
    /// conversation and a full-screen surface can say the cursor shape
    /// again.
    full_screen: bool,
}

/// Draw a frame, then bring the cursor shape and title up to date.
pub(super) fn present(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    term_lock: &TermLock,
    app: &mut App,
    armed: bool,
    panic_in_frame: bool,
    presented: &mut Presented,
) -> Result<()> {
    draw(terminal, term_lock, app, armed, panic_in_frame)?;
    // A terminal may keep a cursor shape per screen buffer, and a
    // full-screen surface owns its own, so crossing either way forgets what
    // was sent.
    if app.screen.is_full_screen() != presented.full_screen {
        presented.full_screen = app.screen.is_full_screen();
        presented.cursor_shape = None;
    }
    let _guard = term_lock.lock();
    set_cursor_shape(&mut presented.cursor_shape, wanted_cursor_shape(app))?;
    set_title(&mut presented.title, wanted_title(app))?;
    Ok(())
}

/// Fold one `ServerEvent::BeatSync` into `app.beats` using kernel wallclock
/// (`ActorHandle::kernel_now_ns`) on the shared timebase.
pub(super) fn observe_beat_sync(
    app: &mut App,
    context_id: ContextId,
    beat_ref: kaijutsu_audio::BeatRef,
    now_epoch_ns: u64,
) {
    let now_inst = Instant::now();
    match beat_ref.disposition(now_inst, now_epoch_ns) {
        RefDisposition::Fold(at) => {
            app.beats.observe(context_id, beat_ref, at, now_inst);
        }
        RefDisposition::Touch | RefDisposition::Drop => {
            app.beats.touch(&context_id, now_inst);
        }
    }
}

/// The beat timer's state: when the loop next wakes for the playing track's
/// onset, and the tempo that wake is re-armed with.
pub(super) struct Beat {
    /// `None` while the timer is off.
    pub(super) wake: Option<Instant>,
    pub(super) tempo_bps: f64,
}

/// Whether the beat timer should be armed (focused and a track is playing),
/// preventing refresh rounds from re-arming after `FocusLost`.
fn beat_wake_armed(app: &App) -> bool {
    app.focused && app.playing_track().is_some()
}

/// Re-arm the beat timer from the playing track's live phasor position and
/// its last-polled tempo. `None` while nothing is playing or its phasor
/// hasn't anchored yet — the timer arm's `if ls.beat.wake.is_some()` guard
/// then simply stays off until the next refresh finds one.
pub(super) fn rearm_beat_wake(app: &App, beat: &mut Beat) {
    if !beat_wake_armed(app) {
        beat.wake = None;
        return;
    }
    let Some(track) = app.playing_track() else {
        beat.wake = None;
        return;
    };
    let now = Instant::now();
    let Some(position) = app.beats.beat_position(&track.score_context_id, now) else {
        beat.wake = None;
        return;
    };
    beat.tempo_bps = track.tempo_bps();
    // No tempo, no onset: `next_onset` would answer `now` and the arm would spin.
    if beat.tempo_bps <= 0.0 {
        beat.wake = None;
        return;
    }
    beat.wake = Some(picker::next_onset(position, beat.tempo_bps, now));
}

/// Pre-built frame payload computed outside `TermLock` and `?2026` so heavy
/// ABC engraving, SVG rasterization, and base64 encoding never stall the key
/// reader or hold the terminal inside a synchronized update.
enum PreparedFrame {
    Picker,
    Ledger,
    Boards,
    Stage(crate::stage::PreparedStage),
    Diagnostics,
    Conversation(render::PreparedScreen),
    Surface {
        lines: Vec<ratatui::text::Line<'static>>,
        cursor: Option<(u16, u16)>,
    },
}

/// One frame of the owned screen, inside one synchronized update.
///
/// `?2026` brackets the frame so a terminal that supports it shows the whole
/// redraw at once; one that does not ignores the two sequences.
fn draw(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    term_lock: &TermLock,
    app: &mut App,
    armed: bool,
    probe_panic: bool,
) -> Result<()> {
    // The status line's live pulse dot — the one place this crate samples
    // the phasor's envelope against a real clock; `App::track_figure` only
    // projects the value stamped here.
    app.track_pulse = app
        .playing_track()
        .is_some_and(|t| app.beats.envelope(&t.score_context_id, Instant::now()) > 0.5);

    // Build the frame (and any Kitty rasterization/base64) before taking the
    // terminal lock or opening `?2026`.
    let size = terminal.size()?;
    let palette = app.palette;
    let prepared = match &mut app.screen {
        ScreenMode::Conversation if app.overlay.picker().is_some() => PreparedFrame::Picker,
        ScreenMode::Conversation if app.overlay.ledger().is_some() => PreparedFrame::Ledger,
        ScreenMode::Conversation if app.overlay.boards().is_some() => PreparedFrame::Boards,
        ScreenMode::Conversation if app.overlay.stage().is_some() => {
            PreparedFrame::Stage(crate::stage::prepare_stage(app, size.width, size.height, armed))
        }
        ScreenMode::Conversation if app.overlay.diagnostics().is_some() => PreparedFrame::Diagnostics,
        ScreenMode::Conversation => PreparedFrame::Conversation(render::prepare_screen(
            app,
            size.width,
            size.height,
            kaijutsu_types::now_millis(),
            armed,
        )),
        ScreenMode::Editor(screen) => {
            let frame = editor::editor_frame(screen, size.width, size.height, &palette);
            PreparedFrame::Surface {
                lines: frame.lines,
                cursor: Some(frame.cursor),
            }
        }
        ScreenMode::Diff(screen) => PreparedFrame::Surface {
            lines: screen.frame(size.height, &palette),
            cursor: None,
        },
        ScreenMode::Score(screen) => PreparedFrame::Surface {
            lines: screen.frame(size.width, size.height, &palette, &mut app.kitty),
            cursor: None,
        },
    };
    let kitty_wire = app.kitty.take_pending_wire();

    let _guard = term_lock.lock();
    crossterm::execute!(io::stdout(), BeginSynchronizedUpdate).context("begin a frame")?;
    let drawn = write_frame(terminal, app, armed, probe_panic, prepared, kitty_wire);
    // The update is ended whatever the frame did: a terminal left inside a
    // synchronized update shows nothing at all. A panic unwinds past this
    // one, which is why `restore_terminal` ends it too.
    let ended = crossterm::execute!(io::stdout(), EndSynchronizedUpdate).context("end a frame");
    // The frame's own error is the one that says what went wrong.
    drawn?;
    ended
}

/// Write pre-encoded Kitty graphics commands and paint the prepared frame.
fn write_frame(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    armed: bool,
    probe_panic: bool,
    prepared: PreparedFrame,
    kitty_wire: Vec<String>,
) -> Result<()> {
    assert!(!probe_panic, "KAIJUTSU_TUI_PROBE_PANIC: panicking inside a frame");
    if !kitty_wire.is_empty() {
        use std::io::Write as _;
        let mut stdout = io::stdout();
        for cmd in kitty_wire {
            stdout.write_all(cmd.as_bytes()).context("write kitty graphics command")?;
        }
        stdout.flush().context("flush kitty graphics commands")?;
    }
    match prepared {
        PreparedFrame::Picker => render::draw_picker(terminal, app, armed)?,
        PreparedFrame::Ledger => render::draw_ledger(terminal, app, armed)?,
        PreparedFrame::Boards => render::draw_boards(terminal, app, armed)?,
        PreparedFrame::Stage(stage) => crate::stage::draw_prepared_stage(terminal, stage)?,
        PreparedFrame::Diagnostics => render::draw_diagnostics(terminal, app, armed)?,
        PreparedFrame::Conversation(screen) => render::draw_prepared_screen(terminal, screen)?,
        PreparedFrame::Surface { lines, cursor } => render::draw_surface(terminal, lines, cursor)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The beat timer is armed only while someone is looking: the refresh
    /// round re-arms it on its own cadence, and an unfocused client that
    /// re-armed there would animate the pulse again a round after the
    /// `FocusLost` that stopped it.
    #[test]
    fn the_beat_timer_stays_disarmed_while_unfocused() {
        let mut app = App::new("ann");
        app.tracks = vec![crate::picker::TrackRow {
            id: "t1".to_string(),
            score_context_id: ContextId::new(),
            playing: true,
            bpm: Some(120),
            bar: 1,
            beat: 1,
        }];
        assert!(beat_wake_armed(&app), "a playing track arms the timer while focused");
        app.focused = false;
        assert!(!beat_wake_armed(&app), "nothing animates for a terminal nobody is looking at");

        let mut beat = Beat { wake: Some(Instant::now()), tempo_bps: 2.0 };
        rearm_beat_wake(&app, &mut beat);
        assert_eq!(beat.wake, None, "an unfocused re-arm disarms instead");
    }

    /// A track with no known tempo has no onset to wait for: arming at
    /// `now` would fire the beat arm with `sleep(0)` forever.
    #[test]
    fn an_unknown_tempo_leaves_the_beat_timer_disarmed() {
        let score = ContextId::new();
        let mut app = App::new("ann");
        app.tracks = vec![crate::picker::TrackRow {
            id: "t1".to_string(),
            score_context_id: score,
            playing: true,
            bpm: None,
            bar: 1,
            beat: 1,
        }];
        let anchor = kaijutsu_audio::BeatRef { beat: 0.0, tempo_bps: 2.0, epoch_ns: 0 };
        observe_beat_sync(&mut app, score, anchor, 0);
        assert!(app.beats.beat_position(&score, Instant::now()).is_some(), "the phasor is anchored");

        let mut beat = Beat { wake: None, tempo_bps: 0.0 };
        rearm_beat_wake(&app, &mut beat);
        assert_eq!(beat.wake, None, "an unknown tempo must not arm the timer");

        app.tracks[0].bpm = Some(120);
        rearm_beat_wake(&app, &mut beat);
        assert!(beat.wake.is_some(), "a known tempo arms it");
    }
}
