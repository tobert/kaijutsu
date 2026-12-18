//! Library entry seam for launching the TUI from the standalone `kaijutsu-tui`
//! binary or a linked all-in-one `kaijutsu` launcher.
//!
//! Two entry modes keep existing scripts working while preventing legacy
//! auto-dial, ambient keys, or insecure connects on the new console path:
//! - [`TuiEntryMode::LegacyDirect`]: preserves `kaijutsu-tui`'s historical
//!   behavior of dialing `host:port` (default `localhost:2222`) immediately.
//! - [`TuiEntryMode::ConsoleEntry`]: opens the local welcome surface (with
//!   either `Welcome` or `Connect` target-selection intent) and never dials
//!   implicitly. Connecting on this path requires an explicit
//!   [`VerifiedConsoleTarget`] bound to a pinned host fingerprint, explicit key,
//!   and explicit owner, with `insecure` forbidden and no auto-create.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use kaijutsu_client::{HostKeyPolicy, KeyArgs, SshConfig};

use crate::bridge::KernelBridge;
use crate::console::{ConsoleAdapter, ConsoleSession};

/// How the TUI was invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiEntryMode {
    /// Standalone `kaijutsu-tui` invocation: dials the target host immediately.
    LegacyDirect,
    /// Linked `kaijutsu` console entry: opens local welcome or target selection,
    /// never auto-dialing `localhost:2222`, never using ambient keys, and never
    /// allowing `--insecure`.
    #[default]
    ConsoleEntry,
}

/// Linked entry intent for [`TuiEntryMode::ConsoleEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConsoleEntryIntent {
    /// Default local welcome surface (Start here / Connect / Resume).
    #[default]
    Welcome,
    /// Explicit Connect target-selection view (no implicit dial).
    Connect {
        prefill_host: Option<String>,
        port: u16,
    },
}

/// Explicit verified connection target for the new console path.
///
/// Bound to a pinned host fingerprint, an explicit non-ambient key, and an
/// explicit owner principal/name. Never allows `insecure` host-key bypass and
/// never auto-creates contexts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedConsoleTarget {
    pub host: String,
    pub port: u16,
    /// Pinned SSH host-key fingerprint (non-empty).
    pub pinned_host_fingerprint: String,
    /// Explicit key path or fingerprint (no ambient ssh-agent fallback).
    pub explicit_key: ExplicitKeyRef,
    /// Explicit owner name/principal bound to the target.
    pub owner: String,
}

/// Explicit key reference with no ambient fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplicitKeyRef {
    File(PathBuf),
    Fingerprint(String),
}

impl VerifiedConsoleTarget {
    /// Validate that every required binding is present and non-empty.
    pub fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty() {
            bail!("verified console target requires a non-empty host");
        }
        if self.pinned_host_fingerprint.trim().is_empty() {
            bail!("verified console target requires a pinned host fingerprint");
        }
        match &self.explicit_key {
            ExplicitKeyRef::File(path) if path.as_os_str().is_empty() => {
                bail!("verified console target requires a non-empty explicit key path");
            }
            ExplicitKeyRef::Fingerprint(fp) if fp.trim().is_empty() => {
                bail!("verified console target requires a non-empty explicit key fingerprint");
            }
            _ => {}
        }
        if self.owner.trim().is_empty() {
            bail!("verified console target requires an explicit owner");
        }
        Ok(())
    }
}

/// Plain launch options shared between the standalone binary and a linked
/// launcher crate.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub mode: TuiEntryMode,
    /// Intent for [`TuiEntryMode::ConsoleEntry`] (`Welcome` vs `Connect`).
    pub intent: ConsoleEntryIntent,
    /// Explicit verified target bound to pin, key, and owner (optional; never
    /// fabricated from defaults).
    pub verified_target: Option<VerifiedConsoleTarget>,
    /// Legacy direct-dial fields (honored only under [`TuiEntryMode::LegacyDirect`]).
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
            intent: ConsoleEntryIntent::Welcome,
            verified_target: None,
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
    /// Legacy direct dial (`kaijutsu-tui` binary only).
    LegacyConnectNow { host: String, port: u16 },
    /// Verified console connect (requires explicit pin, key, owner, non-insecure,
    /// and no auto-create).
    VerifiedConsoleConnect(VerifiedConsoleTarget),
    /// Render the local welcome/setup surface with no automatic network dial.
    LocalWelcome { intent: ConsoleEntryIntent },
}

/// Decide whether launching with `opts` opens local welcome or connects.
///
/// Under [`TuiEntryMode::ConsoleEntry`]:
/// - `insecure == true` is rejected (holds at `LocalWelcome`).
/// - `Connect` intent opens target selection on `LocalWelcome` with no implicit dial.
/// - Only an explicit, valid [`VerifiedConsoleTarget`] (bound to pinned host
///   fingerprint, explicit key, and explicit owner) with `Welcome` intent and
///   `!insecure` can proceed to [`InitialSurface::VerifiedConsoleConnect`].
pub fn resolve_initial_surface(opts: &TuiLaunchOptions) -> InitialSurface {
    match opts.mode {
        TuiEntryMode::LegacyDirect => InitialSurface::LegacyConnectNow {
            host: opts.host.clone().unwrap_or_else(|| "localhost".to_string()),
            port: opts.port,
        },
        TuiEntryMode::ConsoleEntry => {
            if opts.insecure || matches!(opts.intent, ConsoleEntryIntent::Connect { .. }) {
                return InitialSurface::LocalWelcome {
                    intent: opts.intent.clone(),
                };
            }
            if let Some(target) = opts.verified_target.as_ref()
                && target.validate().is_ok()
            {
                return InitialSurface::VerifiedConsoleConnect(target.clone());
            }
            InitialSurface::LocalWelcome {
                intent: opts.intent.clone(),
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

/// Run the console host on a connection the caller has already made.
///
/// This is where [`TuiEntryMode::ConsoleEntry`] leads once a launcher holds a
/// [`KernelBridge`] built from a [`VerifiedConsoleTarget`]: the host runs the
/// console, and a handoff to a collaborator ends it and starts the ordinary
/// seat. Nothing here dials, reads a key file or creates a context; that stays
/// the caller's, and [`run_direct`] still refuses `ConsoleEntry`.
pub async fn run_console_host(
    bridge: KernelBridge,
    config: crate::console::live::LiveConsoleConfig,
    identity: String,
    opts: &TuiLaunchOptions,
) -> Result<()> {
    crate::console::host::run_console(bridge, config, identity, opts.kitty_keyboard, opts.kitty_graphics).await
}

/// Connect directly over SSH and run the live TUI event loop.
///
/// **LegacyDirect only.** Rejects [`TuiEntryMode::ConsoleEntry`] before any
/// network or key I/O so the new console path can never inherit localhost
/// defaults, ambient keys, `from_insecure`, or `open_last_or_root` auto-create.
pub async fn run_direct(opts: TuiLaunchOptions) -> Result<()> {
    if opts.mode != TuiEntryMode::LegacyDirect {
        bail!(
            "run_direct is restricted to LegacyDirect; ConsoleEntry requires verified local welcome/bootstrap handling before any I/O"
        );
    }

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

    fn valid_target() -> VerifiedConsoleTarget {
        VerifiedConsoleTarget {
            host: "127.0.0.1".to_string(),
            port: 2222,
            pinned_host_fingerprint: "SHA256:localpin01".to_string(),
            explicit_key: ExplicitKeyRef::File(PathBuf::from("/work/home/id_ed25519")),
            owner: "person".to_string(),
        }
    }

    #[test]
    fn console_entry_never_auto_dials_without_verified_target() {
        let mut opts = TuiLaunchOptions::default();
        opts.host = Some("zorak.example".to_string());
        assert_eq!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome {
                intent: ConsoleEntryIntent::Welcome,
            }
        );
    }

    #[test]
    fn console_entry_connect_intent_opens_target_selection_with_no_implicit_dial() {
        let mut opts = TuiLaunchOptions::default();
        opts.intent = ConsoleEntryIntent::Connect {
            prefill_host: Some("zorak.example".to_string()),
            port: 2222,
        };
        opts.verified_target = Some(valid_target());
        assert_eq!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome {
                intent: ConsoleEntryIntent::Connect {
                    prefill_host: Some("zorak.example".to_string()),
                    port: 2222,
                },
            }
        );
    }

    #[test]
    fn console_entry_requires_pin_explicit_key_owner_and_forbids_insecure() {
        let mut opts = TuiLaunchOptions::default();
        opts.verified_target = Some(valid_target());
        assert!(matches!(
            resolve_initial_surface(&opts),
            InitialSurface::VerifiedConsoleConnect(_)
        ));

        // Insecure is rejected even with a verified target.
        opts.insecure = true;
        assert!(matches!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome { .. }
        ));
        opts.insecure = false;

        // Missing pin, explicit key, or owner stays on LocalWelcome.
        let mut missing_pin = valid_target();
        missing_pin.pinned_host_fingerprint.clear();
        opts.verified_target = Some(missing_pin);
        assert!(matches!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome { .. }
        ));

        let mut missing_owner = valid_target();
        missing_owner.owner.clear();
        opts.verified_target = Some(missing_owner);
        assert!(matches!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome { .. }
        ));

        let mut missing_key = valid_target();
        missing_key.explicit_key = ExplicitKeyRef::Fingerprint(String::new());
        opts.verified_target = Some(missing_key);
        assert!(matches!(
            resolve_initial_surface(&opts),
            InitialSurface::LocalWelcome { .. }
        ));
    }

    #[tokio::test]
    async fn run_direct_rejects_console_entry_before_any_io() {
        let opts = TuiLaunchOptions::default();
        assert_eq!(opts.mode, TuiEntryMode::ConsoleEntry);
        let err = run_direct(opts)
            .await
            .expect_err("ConsoleEntry must be rejected by run_direct before any I/O");
        assert!(
            err.to_string().contains("LegacyDirect"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn legacy_direct_keeps_localhost_default() {
        let mut opts = TuiLaunchOptions::default();
        opts.mode = TuiEntryMode::LegacyDirect;
        assert_eq!(
            resolve_initial_surface(&opts),
            InitialSurface::LegacyConnectNow {
                host: "localhost".to_string(),
                port: 2222,
            }
        );
    }
}
