//! Library entry seam for launching the TUI from the standalone `kaijutsu-tui`
//! binary or a linked all-in-one `kaijutsu` launcher.
//!
//! Two entry modes keep existing scripts working while preventing legacy
//! auto-dial on the new console entry path:
//! - [`TuiEntryMode::LegacyDirect`]: preserves `kaijutsu-tui`'s historical
//!   behavior of dialing `host:port` (default `localhost:2222`) immediately.
//! - [`TuiEntryMode::ConsoleEntry`]: opens the local welcome surface when no
//!   explicit connection target is verified, rather than dialing `localhost:2222`
//!   behind the person's back.

use std::time::Duration;

use anyhow::Result;
use kaijutsu_client::{HostKeyPolicy, KeyArgs, SshConfig};

use crate::bridge::KernelBridge;
use crate::console::{ConsoleAdapter, ConsoleSession, WelcomeStatusSummary};

/// How the TUI was invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiEntryMode {
    /// Standalone `kaijutsu-tui` invocation: dials the target host immediately.
    LegacyDirect,
    /// Linked `kaijutsu` console entry: opens local welcome unless an explicit
    /// verified target is passed.
    #[default]
    ConsoleEntry,
}

/// Pure launch options shared between the standalone binary and a linked
/// launcher crate.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub mode: TuiEntryMode,
    /// Explicit host. `None` under [`TuiEntryMode::ConsoleEntry`] opens local
    /// welcome instead of dialing `localhost`.
    pub host: Option<String>,
    pub port: u16,
    pub user: Option<String>,
    pub insecure: bool,
    pub key: KeyArgs,
    pub context: Option<String>,
    pub parent: Option<String>,
    pub character: Option<String>,
    pub connect_timeout: Duration,
    pub diff: Option<Vec<String>>,
    pub kitty_keyboard: bool,
    pub kitty_graphics: Option<bool>,
}

impl Default for TuiLaunchOptions {
    fn default() -> Self {
        Self {
            mode: TuiEntryMode::ConsoleEntry,
            host: None,
            port: 2222,
            user: None,
            insecure: false,
            key: KeyArgs {
                key_file: None,
                key_fingerprint: None,
            },
            context: None,
            parent: None,
            character: None,
            connect_timeout: Duration::from_secs(30),
            diff: None,
            kitty_keyboard: false,
            kitty_graphics: None,
        }
    }
}

/// Where the TUI starts before touching the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialSurface {
    /// Dial the kernel immediately and attach to a context.
    ConnectNow { host: String, port: u16 },
    /// Render the local welcome/setup surface with no automatic network dial.
    LocalWelcome { prefill_host: Option<String>, port: u16 },
}

/// Decide whether launching with `opts` opens local welcome or dials directly.
///
/// Under [`TuiEntryMode::ConsoleEntry`], an empty or incomplete local setup
/// never auto-dials `localhost:2222`: the person chooses Start here, Connect,
/// or Resume from the local welcome surface first.
pub fn resolve_initial_surface(
    opts: &TuiLaunchOptions,
    status: &WelcomeStatusSummary,
) -> InitialSurface {
    match opts.mode {
        TuiEntryMode::LegacyDirect => InitialSurface::ConnectNow {
            host: opts.host.clone().unwrap_or_else(|| "localhost".to_string()),
            port: opts.port,
        },
        TuiEntryMode::ConsoleEntry => {
            if let Some(host) = opts.host.as_deref().filter(|h| !h.trim().is_empty()) {
                if status.has_verified_identity && !status.ambiguous_identity {
                    InitialSurface::ConnectNow {
                        host: host.to_string(),
                        port: opts.port,
                    }
                } else {
                    InitialSurface::LocalWelcome {
                        prefill_host: Some(host.to_string()),
                        port: opts.port,
                    }
                }
            } else {
                InitialSurface::LocalWelcome {
                    prefill_host: None,
                    port: opts.port,
                }
            }
        }
    }
}

/// Build an offline/testable console session from any [`ConsoleAdapter`].
///
/// Linked launchers and synthetic harnesses can drive this directly without
/// spawning an SSH connection.
pub fn open_console_session<A: ConsoleAdapter>(adapter: A) -> ConsoleSession<A> {
    ConsoleSession::new(adapter)
}

/// Connect directly over SSH and run the live TUI event loop.
///
/// Used by `kaijutsu-tui` (`LegacyDirect`) and by linked launchers once a
/// connection target and identity are resolved.
pub async fn run_direct(opts: TuiLaunchOptions) -> Result<()> {
    let host = opts.host.unwrap_or_else(|| "localhost".to_string());
    let config = SshConfig {
        host,
        port: opts.port,
        username: opts.user.unwrap_or_else(whoami::username),
        key_source: opts.key.key_source()?,
        host_key_policy: HostKeyPolicy::from_insecure(opts.insecure),
    };
    let identity = config.username.clone();

    let bridge = KernelBridge::connect(
        config,
        opts.parent,
        opts.character,
        opts.connect_timeout,
    )
    .await?;

    let start = match &opts.context {
        Some(target) => bridge.open(target).await?,
        None => bridge.open_last_or_root().await?,
    };
    tracing::info!(context = %start.id.short(), label = %start.label, "attached");

    crate::run::run(
        bridge,
        start,
        identity,
        opts.diff,
        opts.kitty_keyboard,
        opts.kitty_graphics,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_entry_never_auto_dials_without_explicit_host() {
        let opts = TuiLaunchOptions::default();
        let ready = WelcomeStatusSummary {
            has_verified_identity: true,
            ambiguous_identity: false,
        };
        assert_eq!(
            resolve_initial_surface(&opts, &ready),
            InitialSurface::LocalWelcome {
                prefill_host: None,
                port: 2222,
            }
        );
    }

    #[test]
    fn console_entry_holds_at_welcome_when_identity_is_missing_or_ambiguous() {
        let mut opts = TuiLaunchOptions::default();
        opts.host = Some("zorak.example".to_string());

        let missing = WelcomeStatusSummary {
            has_verified_identity: false,
            ambiguous_identity: false,
        };
        assert_eq!(
            resolve_initial_surface(&opts, &missing),
            InitialSurface::LocalWelcome {
                prefill_host: Some("zorak.example".to_string()),
                port: 2222,
            }
        );

        let ambiguous = WelcomeStatusSummary {
            has_verified_identity: true,
            ambiguous_identity: true,
        };
        assert_eq!(
            resolve_initial_surface(&opts, &ambiguous),
            InitialSurface::LocalWelcome {
                prefill_host: Some("zorak.example".to_string()),
                port: 2222,
            }
        );
    }

    #[test]
    fn legacy_direct_keeps_localhost_default() {
        let mut opts = TuiLaunchOptions::default();
        opts.mode = TuiEntryMode::LegacyDirect;
        let empty = WelcomeStatusSummary::default();
        assert_eq!(
            resolve_initial_surface(&opts, &empty),
            InitialSurface::ConnectNow {
                host: "localhost".to_string(),
                port: 2222,
            }
        );
    }
}
