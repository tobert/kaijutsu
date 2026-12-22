//! `kaijutsu-mcp pane`: read, wake or press Enter in a listed tmux pane.
//!
//! The helper that runs this (the `tmux-wake` skill) can send one fixed line or
//! a bare Enter, never text of its own. `KJ_WAKE_PANES` holds the allowed panes
//! and belongs to whoever starts the helper, so it is read from the
//! environment and has no flag.
//!
//! A read returns a stamp of the screen, and a key press must give it back. A
//! dialog that opened or changed since that read refuses the key.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;

/// The only text this command types.
pub const WAKE_LINE: &str = "Check messages in kaijutsu tools.";
/// Allowed pane ids, separated by spaces.
pub const PANES_VAR: &str = "KJ_WAKE_PANES";

/// Terminal UIs can take text and Enter arriving together as one paste.
const ENTER_DELAY: Duration = Duration::from_millis(300);

#[derive(Subcommand, Debug)]
pub enum PaneCommand {
    /// List the panes named in KJ_WAKE_PANES.
    List,
    /// Print a pane's visible screen, then its stamp as `[stamp ...]`.
    Read {
        /// tmux pane id, such as `%12`.
        pane: String,
    },
    /// Type "Check messages in kaijutsu tools." and press Enter. Sends nothing
    /// if the screen changed since the read that gave the stamp.
    Wake {
        /// tmux pane id, such as `%12`.
        pane: String,
        /// The stamp from the latest `read` of this pane.
        stamp: String,
    },
    /// Press Enter and nothing else. Sends nothing if the screen changed since
    /// the read that gave the stamp.
    Enter {
        /// tmux pane id, such as `%12`.
        pane: String,
        /// The stamp from the latest `read` of this pane.
        stamp: String,
    },
}

pub fn run(command: PaneCommand) -> Result<()> {
    let allowed = std::env::var(PANES_VAR).unwrap_or_default();
    let own = std::env::var("TMUX_PANE").ok();
    match command {
        PaneCommand::List => {
            for pane in allowed.split_whitespace() {
                println!("{pane}");
            }
        }
        PaneCommand::Read { pane } => {
            check_pane(&pane, &allowed, own.as_deref())?;
            let screen = capture(&pane)?;
            println!("{}\n[stamp {}]", screen.trim_end(), stamp(&screen));
        }
        PaneCommand::Wake { pane, stamp } => {
            check_pane(&pane, &allowed, own.as_deref())?;
            check_unchanged(&pane, &stamp)?;
            tmux(&["send-keys", "-t", &pane, "-l", WAKE_LINE])?;
            std::thread::sleep(ENTER_DELAY);
            tmux(&["send-keys", "-t", &pane, "Enter"])
                .context("the wake line was typed but Enter was not pressed")?;
            println!("woke {pane}");
        }
        PaneCommand::Enter { pane, stamp } => {
            check_pane(&pane, &allowed, own.as_deref())?;
            check_unchanged(&pane, &stamp)?;
            tmux(&["send-keys", "-t", &pane, "Enter"])?;
            println!("pressed Enter in {pane}");
        }
    }
    Ok(())
}

fn check_pane(pane: &str, allowed: &str, own: Option<&str>) -> Result<()> {
    let digits = pane.strip_prefix('%').unwrap_or_default();
    ensure!(
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        "nothing was sent: '{pane}' is not a pane id such as %12"
    );
    ensure!(
        allowed.split_whitespace().any(|p| p == pane),
        "nothing was sent: {pane} is not in {PANES_VAR}"
    );
    ensure!(own != Some(pane), "nothing was sent: {pane} is this helper's own pane");
    Ok(())
}

fn check_unchanged(pane: &str, expected: &str) -> Result<()> {
    // Keys sent in copy mode drive tmux, not the program in the pane.
    let mode = tmux(&["display-message", "-p", "-t", pane, "#{pane_in_mode}"])?;
    ensure!(mode.trim() == "0", "nothing was sent: {pane} is in copy mode");
    if stamp(&capture(pane)?) != expected {
        bail!("nothing was sent: the screen of {pane} changed since that read; read it again");
    }
    Ok(())
}

fn capture(pane: &str) -> Result<String> {
    tmux(&["capture-pane", "-p", "-t", pane])
}

/// Compared only between runs of one binary, so the std hasher is enough.
fn stamp(screen: &str) -> String {
    let mut hasher = DefaultHasher::new();
    screen.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn tmux(args: &[&str]) -> Result<String> {
    let out = Command::new("tmux").args(args).output().context("could not run tmux")?;
    ensure!(
        out.status.success(),
        "tmux {} failed: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
