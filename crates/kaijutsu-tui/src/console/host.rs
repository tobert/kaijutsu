//! The console's host loop: keys and the adapter's answers drive one
//! [`ConsoleSession`] until the person quits or enters a collaborator, and a
//! handoff ends the console and starts the ordinary seat ([`crate::run::run`]).
//!
//! There is one chat surface. The console never renders a collaborator's
//! conversation: after `g` it leaves the screen, says so on the shell's own
//! screen, and `run::run` takes the terminal for the collaborator as it does
//! for any context.
//!
//! # Handoff
//!
//! The id comes only from [`ConsoleSession::take_handoff`], which reads it off
//! the surface the adapter admitted. Time has passed since the adapter verified
//! it, so [`LiveConsoleAdapter::verify_handoff`] reads the context back again
//! against the adapter's own table (label, performer, not a console, not the
//! assist, not archived) before the loop returns [`HostExit::Handoff`]. If that
//! fails or times out the person stays in the console with a notice.
//!
//! # Exit
//!
//! `Ctrl-D` on an empty draft quits the console; so does a closed key channel.
//! After a handoff the ordinary seat's own quit (`:q`) ends the process; it does
//! not return to the console.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::Event;
use kaijutsu_client::ContextInfo;
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use crate::bridge::KernelBridge;
use crate::present::Palette;

use super::live::{LiveConsoleAdapter, LiveConsoleConfig, pump};
use super::render::render_session;
use super::state::{ConsoleNotice, ConsoleSession};

/// How often the loop pumps the adapter and redraws with no key.
const TICK: Duration = Duration::from_millis(80);
/// How long the pre-handoff read-back may take before the person is kept in
/// the console.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// How the console ended.
#[derive(Debug, Clone)]
pub enum HostExit {
    Quit,
    /// The person entered this collaborator, verified a moment ago.
    Handoff(ContextInfo),
}

/// Drive `session` until it quits or hands off. Generic over the backend and
/// the key source so a test drives it with a `TestBackend` and a channel; it
/// touches no real terminal.
pub async fn drive<B: Backend>(
    session: &mut ConsoleSession<LiveConsoleAdapter>,
    terminal: &mut Terminal<B>,
    keys: &mut mpsc::Receiver<Event>,
    palette: &Palette,
) -> Result<HostExit> {
    let started = Instant::now();
    let mut tick = tokio::time::interval(TICK);
    loop {
        let now_ms = started.elapsed().as_millis() as u64;
        draw(session, terminal, palette, now_ms)?;
        tokio::select! {
            event = keys.recv() => match event {
                None => return Ok(HostExit::Quit),
                Some(Event::Key(key)) => session.handle_key_at(key, now_ms),
                Some(Event::Paste(text)) => session.handle_paste(&text),
                Some(_) => {}
            },
            _ = tick.tick() => pump(session),
        }
        if session.quit {
            return Ok(HostExit::Quit);
        }
        if let Some(context) = session.take_handoff() {
            match tokio::time::timeout(VERIFY_TIMEOUT, session.adapter.verify_handoff(context)).await {
                Ok(Ok(info)) => return Ok(HostExit::Handoff(info)),
                Ok(Err(why)) => stay(session, format!("Not entering {}: {why}. You are still in the console.", context.short())),
                Err(_) => stay(session, format!("Not entering {}: the kernel did not answer in time. You are still in the console.", context.short())),
            }
        }
    }
}

fn stay(session: &mut ConsoleSession<LiveConsoleAdapter>, text: String) {
    session.notice = Some(ConsoleNotice { text, is_warning: true });
}

fn draw<B: Backend>(
    session: &mut ConsoleSession<LiveConsoleAdapter>,
    terminal: &mut Terminal<B>,
    palette: &Palette,
    now_ms: u64,
) -> Result<()> {
    terminal
        .draw(|frame| {
            let area = frame.area();
            render_session(session, area, frame.buffer_mut(), palette);
        })
        .map_err(|e| anyhow::anyhow!("draw the console: {e}"))?;
    let size = terminal.size().map_err(|e| anyhow::anyhow!("read the terminal size: {e}"))?;
    session.on_frame_drawn(now_ms, size.width, size.height);
    Ok(())
}

/// Gives the screen back on every way out, including a panic in the loop.
struct Screen {
    terminal: Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    term_lock: crate::run::TermLock,
    reader_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    left: bool,
}

impl Screen {
    fn leave(&mut self) {
        if !self.left {
            self.left = true;
            crate::run::leave_terminal(&mut self.terminal, &self.term_lock, &self.reader_stop);
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Open the console on `bridge`'s connection, run it on the real terminal,
/// and, if the person enters a collaborator, leave the console's screen, say so
/// on the shell's own screen, and run the ordinary seat on it.
///
/// Establishing `bridge` (a verified target, an explicit key) is the caller's
/// job: nothing here dials or reads a key.
pub async fn run_console(
    bridge: KernelBridge,
    config: LiveConsoleConfig,
    identity: String,
    kitty_keyboard: bool,
    kitty_graphics: Option<bool>,
) -> Result<()> {
    let mut adapter = LiveConsoleAdapter::new(bridge.actor().clone(), tokio::runtime::Handle::current(), config);
    let state = adapter.authenticate().await;
    let mut session = ConsoleSession::from_authenticated(adapter, state);

    // The screen is taken after the connection is up, as `run::run` does.
    let terminal = crate::run::enter_terminal().context("take the alternate screen for the console")?;
    let term_lock: crate::run::TermLock = std::sync::Arc::new(parking_lot::Mutex::new(()));
    let (key_tx, mut key_rx) = mpsc::channel::<Event>(64);
    let reader_stop = crate::run::spawn_key_reader(term_lock.clone(), key_tx);
    let mut screen = Screen { terminal, term_lock, reader_stop, left: false };
    let palette = Palette::tokyo_midnight();

    let exit = drive(&mut session, &mut screen.terminal, &mut key_rx, &palette).await;
    // The console's reader and screen go before `run::run` takes its own: two
    // readers would split the person's keys between them.
    screen.leave();
    drop(screen);

    match exit? {
        HostExit::Quit => {
            println!("kaijutsu: console closed.");
            Ok(())
        }
        HostExit::Handoff(info) => {
            println!(
                "kaijutsu: you left the console and are now in '{}', an ordinary context (performed by '{}'). \
                 What you type there starts real turns. `:q` quits; there is no way back to the console from here.",
                crate::terminal_safe::terminal_safe(&info.label),
                crate::terminal_safe::terminal_safe(info.performer.as_deref().unwrap_or("?")),
            );
            crate::run::run(bridge, info, identity, None, kitty_keyboard, kitty_graphics).await
        }
    }
}
