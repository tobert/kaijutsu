//! Canonical rc file paths and the executable subset used by discovery.

use kaijutsu_types::paths;
use regex::Regex;
use std::sync::OnceLock;

/// Administration addresses executable scripts and Markdown companion data.
const RC_FILENAME_PATTERN: &str = r"(S?\d{1,3})-([a-z][a-z0-9_-]*)\.(kai|md)";
const RC_IDENT_PATTERN: &str = r"[a-z][a-z0-9_-]*";

/// Accept only valid lowercase rc directory names (`[a-z][a-z0-9_-]*`).
pub fn is_rc_dir_name(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!(r"^{RC_IDENT_PATTERN}$")).expect("rc ident regex compiles"))
        .is_match(name)
}

fn rc_path_pattern() -> String {
    let verbs = crate::rc::RC_VERBS.join("|");
    let root = paths::RC_ROOT;
    let file = RC_FILENAME_PATTERN;
    format!(r"^{root}/({RC_IDENT_PATTERN})/({verbs})/{file}$")
}

fn rc_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&rc_path_pattern()).expect("rc path regex compiles"))
}

/// Preserve padding and lexical order. Only the legacy prefix is optional.
pub(crate) fn script_key(filename: &str) -> &str {
    filename.strip_prefix('S').unwrap_or(filename)
}

/// The alternate spelling of a lifecycle entry. Shared fragments and data
/// have literal paths: a script may source or read them by name.
pub(crate) fn script_alias(path: &str) -> Option<String> {
    let parts = parse_rc_path(path).ok()?;
    if parts.rc_dir == "lib" || parts.extension != "kai" {
        return None;
    }
    let (dir, file) = path.rsplit_once('/')?;
    Some(match file.strip_prefix('S') {
        Some(bare) => format!("{dir}/{bare}"),
        None => format!("{dir}/S{file}"),
    })
}

/// Accept only canonical executable entries: `[S]XX-name.kai`.
pub fn is_rc_script_filename(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    name.ends_with(".kai") && RE.get_or_init(|| {
        Regex::new(&format!(r"^{RC_FILENAME_PATTERN}$")).expect("rc filename regex compiles")
    })
    .is_match(name)
}

/// Parsed components of a canonical rc script or Markdown data path.
pub struct RcPathParts {
    pub rc_dir: String,
    pub verb: String,
    pub sort_key: String,
    pub name: String,
    pub extension: String,
}

/// Validate and split a canonical rc path.
///
/// Format: `/config/rc/<rc_dir>/<verb>/[S]XX-name.{kai,md}`. The directory and
/// name are lowercase identifiers (`[a-z][a-z0-9_-]*`); sort_key matches
/// `S?\d{1,3}`. Valid verbs are [`crate::rc::RC_VERBS`].
pub fn parse_rc_path(path: &str) -> Result<RcPathParts, String> {
    let caps = rc_path_regex().captures(path).ok_or_else(|| {
        let verbs = crate::rc::RC_VERBS.join(", ");
        format!(
            "invalid rc path: '{path}'\n\
             expected /config/rc/<dir>/<verb>/[S]XX-name.{{kai,md}}\n\
             - dir and name must be lowercase ([a-z][a-z0-9_-]*)\n\
             - verb must be one of: {verbs}\n\
             - sort_key must be 1-3 digits with optional S (e.g. 00, S05, 100)\n\
             - extension must be 'kai' or 'md'"
        )
    })?;
    Ok(RcPathParts {
        rc_dir: caps[1].to_string(),
        verb: caps[2].to_string(),
        sort_key: caps[3].to_string(),
        name: caps[4].to_string(),
        extension: caps[5].to_string(),
    })
}
