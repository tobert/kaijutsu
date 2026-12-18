//! `kaijutsu` binary — the console launcher.
//!
//! Pure dispatch: argv becomes a typed action and main matches it directly.
//! One action runs per invocation. Unwired adapters refuse explicitly; this
//! build never spawns a shell or a legacy binary as a fallback.

use std::ffi::OsString;
use std::process::ExitCode;

use kaijutsu_launcher::{Action, KjMode, parse, render_help};

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    match parse(argv) {
        Ok(Action::Help(topic)) => {
            print!("{}", render_help(topic));
            ExitCode::SUCCESS
        }
        Ok(Action::Version) => {
            println!("kaijutsu {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(action) => unavailable(action),
        Err(error) => {
            eprintln!("kaijutsu: {error}");
            ExitCode::from(2)
        }
    }
}

fn unavailable(action: Action) -> ExitCode {
    let label = match action {
        Action::Welcome => "welcome",
        Action::Connect => "connect",
        Action::Serve => "serve",
        Action::Kj(KjMode::Live, _) => "kj --live",
        Action::Kj(KjMode::Offline, _) => "kj --offline",
        Action::Setup => "setup",
        Action::Doctor => "doctor",
        Action::Help(_) | Action::Version => unreachable!("help and version exit above"),
    };
    eprintln!("kaijutsu: the {label} adapter is unavailable in this launcher build; nothing was run");
    ExitCode::FAILURE
}
