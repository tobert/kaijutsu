//! Pure command dispatch for the `kaijutsu` launcher.
//!
//! `kaijutsu` maps argv to a typed [`Action`] and main matches it directly.
//! Nothing here starts a process or shell, and errors never echo input tokens.
//! Unknown input is refused before any other layer can run.

use std::ffi::{OsStr, OsString};
use std::fmt;

/// What the launcher was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Help(HelpTopic),
    Version,
    Welcome,
    Connect,
    /// Takes no arguments, so admin subcommands are unreachable through `serve`.
    Serve,
    Kj(KjMode, Vec<OsString>),
    Setup,
    Doctor,
}

/// The mode that decides which kernel answers a `kj` verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KjMode {
    Live,
    Offline,
}

/// Help selected by `--help`, `help <topic>`, or a subcommand's `--help`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpTopic {
    General,
    Welcome,
    Connect,
    Serve,
    Kj,
    Setup,
    Doctor,
}

/// A usage refusal. Nothing ran, and no input token is echoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    UnknownCommand,
    UnknownOption,
    UnexpectedArguments { command: Option<&'static str> },
    KjModeRequired,
    KjModeConflict,
    KjVerbRequired,
    UnknownHelpTopic,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCommand => write!(f, "unknown command; nothing was run. Try 'kaijutsu --help'."),
            Self::UnknownOption => write!(f, "unknown option; nothing was run. Try 'kaijutsu --help'."),
            Self::UnexpectedArguments { command: Some(command) } => write!(
                f,
                "'{command}' takes no arguments here; nothing was run. Try 'kaijutsu {command} --help'."
            ),
            Self::UnexpectedArguments { command: None } => {
                write!(f, "unexpected arguments; nothing was run. Try 'kaijutsu --help'.")
            }
            Self::KjModeRequired => write!(f, "'kj' needs --live or --offline; nothing was run."),
            Self::KjModeConflict => write!(f, "'kj' takes one mode flag, --live or --offline, not both or repeated; nothing was run."),
            Self::KjVerbRequired => write!(f, "'kj' needs a verb after its mode; nothing was run."),
            Self::UnknownHelpTopic => write!(
                f,
                "unknown help topic; topics are welcome, connect, serve, kj, setup, doctor; nothing was run."
            ),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parse arguments without reading state, starting a process, or running a shell.
pub fn parse<I>(args: I) -> Result<Action, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let Some(first) = args.next() else { return Ok(Action::Welcome) };
    let rest: Vec<OsString> = args.collect();
    let Some(command) = first.to_str() else { return Err(ParseError::UnknownCommand) };
    match command {
        "-h" | "--help" if rest.is_empty() => Ok(Action::Help(HelpTopic::General)),
        "-h" | "--help" | "-V" | "--version" if !rest.is_empty() => {
            Err(ParseError::UnexpectedArguments { command: None })
        }
        "-V" | "--version" => Ok(Action::Version),
        "help" => parse_help(rest),
        "welcome" => simple(rest, Action::Welcome, HelpTopic::Welcome, "welcome"),
        "connect" => simple(rest, Action::Connect, HelpTopic::Connect, "connect"),
        "serve" => simple(rest, Action::Serve, HelpTopic::Serve, "serve"),
        "setup" => simple(rest, Action::Setup, HelpTopic::Setup, "setup"),
        "doctor" => simple(rest, Action::Doctor, HelpTopic::Doctor, "doctor"),
        "kj" => parse_kj(rest),
        _ if command.starts_with('-') => Err(ParseError::UnknownOption),
        _ => Err(ParseError::UnknownCommand),
    }
}

fn simple(rest: Vec<OsString>, action: Action, topic: HelpTopic, command: &'static str) -> Result<Action, ParseError> {
    match rest.as_slice() {
        [] => Ok(action),
        [only] if is_help(only) => Ok(Action::Help(topic)),
        _ => Err(ParseError::UnexpectedArguments { command: Some(command) }),
    }
}

fn parse_help(rest: Vec<OsString>) -> Result<Action, ParseError> {
    match rest.as_slice() {
        [] => Ok(Action::Help(HelpTopic::General)),
        [topic] => match topic.to_str() {
            Some("general") => Ok(Action::Help(HelpTopic::General)),
            Some("welcome") => Ok(Action::Help(HelpTopic::Welcome)),
            Some("connect") => Ok(Action::Help(HelpTopic::Connect)),
            Some("serve") => Ok(Action::Help(HelpTopic::Serve)),
            Some("kj") => Ok(Action::Help(HelpTopic::Kj)),
            Some("setup") => Ok(Action::Help(HelpTopic::Setup)),
            Some("doctor") => Ok(Action::Help(HelpTopic::Doctor)),
            _ => Err(ParseError::UnknownHelpTopic),
        },
        _ => Err(ParseError::UnexpectedArguments { command: Some("help") }),
    }
}

fn parse_kj(args: Vec<OsString>) -> Result<Action, ParseError> {
    if args.len() == 1 && is_help(&args[0]) {
        return Ok(Action::Help(HelpTopic::Kj));
    }
    let mut live = false;
    let mut offline = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].to_str() {
            Some("--live") if !live => live = true,
            Some("--offline") if !offline => offline = true,
            Some("--live" | "--offline") => return Err(ParseError::KjModeConflict),
            Some("--") => { index += 1; break; }
            _ => break,
        }
        index += 1;
    }
    if live && offline {
        return Err(ParseError::KjModeConflict);
    }
    if !live && !offline {
        return Err(ParseError::KjModeRequired);
    }
    let argv: Vec<OsString> = args.into_iter().skip(index).collect();
    if argv.first().is_none_or(|arg| arg.is_empty()) {
        return Err(ParseError::KjVerbRequired);
    }
    if argv.len() == 1 && is_help(&argv[0]) {
        return Ok(Action::Help(HelpTopic::Kj));
    }
    Ok(Action::Kj(if live { KjMode::Live } else { KjMode::Offline }, argv))
}

fn is_help(arg: &OsStr) -> bool {
    matches!(arg.to_str(), Some("-h" | "--help"))
}

/// Published help text.
pub fn render_help(topic: HelpTopic) -> &'static str {
    match topic {
        HelpTopic::General => HELP_GENERAL,
        HelpTopic::Welcome => "Usage: kaijutsu [welcome]\n\nOpen the local welcome view; no arguments are forwarded.\n",
        HelpTopic::Connect => "Usage: kaijutsu connect\n\nConnect a native client to a kernel; no arguments are forwarded.\n",
        HelpTopic::Serve => "Usage: kaijutsu serve\n\nRun the serving kernel only. No arguments are forwarded, so admin subcommands are unreachable.\n",
        HelpTopic::Kj => HELP_KJ,
        HelpTopic::Setup => "Usage: kaijutsu setup\n\nStart first-run setup; no arguments are forwarded.\n",
        HelpTopic::Doctor => "Usage: kaijutsu doctor\n\nReport local setup status; no arguments are forwarded.\n",
    }
}

const HELP_GENERAL: &str = "\
Usage:
  kaijutsu [welcome] | connect | serve | setup | doctor
  kaijutsu kj (--live | --offline) [--] <kj verb> [arguments...]
  kaijutsu --help | --version

welcome is the no-argument default. serve takes no arguments and never runs
admin commands. kj needs exactly one explicit mode (--live or --offline).
All command adapters are currently unavailable in this build: valid commands
refuse with nonzero status and nothing runs. Unknown input is refused first.
";

const HELP_KJ: &str = "\
Usage:
  kaijutsu kj --live [--] <kj verb> [arguments...]
  kaijutsu kj --offline [--] <kj verb> [arguments...]

--live uses a running kernel over RPC; --offline uses a stopped kernel under
the data-directory lock. Neither falls back to the other or to a shell.
";
