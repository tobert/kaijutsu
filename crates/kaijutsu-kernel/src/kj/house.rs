//! The house verbs: the `kj` verbs that run the kaijutsu house itself.
//!
//! Workers see the verbs their loadout exposes. A dedicated grant can
//! expose one verb without exposing the rest of the house. Handlers still
//! check their own capabilities and targets. See `docs/instrument-design.md`,
//! "Many hands, one trust boundary".
//!
//! Every top-level verb is in exactly one table. A test walks the verbs the
//! command tree reflects, so a new verb fails until it is classified here.

use crate::mcp::{Capability, ContextToolBinding};

/// House verbs. Dedicated grants can expose `kj transport` or `kj cc`.
pub(crate) const HOUSE_VERBS: &[&str] = &[
    "actor",
    "alias", "attach", "audio", "backend", "binding", "cc", "config", "council", "cp",
    "db", "decide", "doc", "embedding", "gate", "hook", "mcp", "midi", "play", "policy",
    "preset", "price", "rc", "roster", "swap", "system", "transport",
];

/// Top-level verbs for direct-actor orchestration: accessible to `supervise` and
/// `house` seats (and `drive` is also reachable by a worker holding `drive`,
/// such as an actor waking `.supervisor`).
pub(crate) const SUPERVISOR_VERBS: &[&str] = &[
    "character", "drive", "interrupt", "ledger", "session",
];

/// Top-level verbs a worker context keeps. Read by the classification test,
/// which is what makes a new verb choose a table.
#[cfg(test)]
pub(crate) const WORKER_VERBS: &[&str] = &[
    "block", "board", "cache", "cas", "context", "diff", "drift", "fork", "stage", "handoff",
    "kaish", "models", "ping", "search", "shadow", "skill", "synth", "tool", "vfs", "vi", "wait", "watch", "whoami", "workspace",
    "xr",
];

/// Short forms of top-level verbs, and the verb each one names.
pub(crate) const VERB_ALIASES: &[(&str, &str)] = &[("ctx", "context"), ("ws", "workspace")];

/// The verb a typed word names: itself, or the verb its short form stands for.
pub(super) fn canonical(word: &str) -> &str {
    VERB_ALIASES
        .iter()
        .find(|(alias, _)| *alias == word)
        .map_or(word, |(_, verb)| verb)
}

/// True if `word` names a house verb.
pub(crate) fn is_house_verb(word: &str) -> bool {
    HOUSE_VERBS.contains(&canonical(word))
}

/// True if `word` names a supervisor orchestration verb.
pub(crate) fn is_supervisor_verb(word: &str) -> bool {
    SUPERVISOR_VERBS.contains(&canonical(word))
}

/// Top-level visibility and dispatch share this check. Handlers still enforce
/// their own capability and target constraints.
pub(crate) fn allows(binding: &ContextToolBinding, word: &str) -> bool {
    let verb = canonical(word);
    allows_without_catalog(binding, verb)
        || (matches!(verb, "price" | "backend" | "character" | "rc" | "config" | "gate")
            && binding.allows(&Capability::Catalog))
}

fn allows_without_catalog(binding: &ContextToolBinding, verb: &str) -> bool {
    if binding.allows(&Capability::House) {
        return true;
    }
    if is_house_verb(verb) {
        return match verb {
            // Entry points only. The parsed command still needs its own grant.
            "audio" => binding.allows(&Capability::Listen) || binding.allows(&Capability::Render),
            "midi" => binding.allows(&Capability::Listen),
            "cc" => binding.allows(&Capability::Cc),
            "transport" => binding.allows(&Capability::Transport),
            _ => false,
        };
    }
    !is_supervisor_verb(verb) || binding.allows(&Capability::Supervise)
        || (matches!(verb, "drive" | "interrupt") && binding.allows(&Capability::Drive))
}

impl super::KjDispatcher {
    // For parsed subcommands outside the catalog, require the entry point
    // independently of catalog. In particular, adding `config-write` alone
    // must not turn a catalog entry point into the whole house verb.
    pub(super) fn require_non_catalog_entry(&self, caller: &super::KjCaller, verb: &str) -> Result<(), super::KjResult> {
        match self.verb_restrictions(caller) {
            Ok(Some(binding)) if !allows_without_catalog(&binding, verb) => Err(super::KjResult::Err(format!(
                "kj {verb}: this operation is outside the catalog grant; nothing was run"
            ))),
            Err(e) => Err(super::KjResult::Err(format!("kj {verb}: authorization unavailable: {e}"))),
            _ => Ok(()),
        }
    }
}

pub(crate) fn filter_help(help: &str, binding: &ContextToolBinding) -> String {
    let mut out = String::with_capacity(help.len());
    let mut group = Group::default();
    let mut in_commands_section = false;
    let mut in_fence = false;
    let mut dropping = false;
    for line in help.split_inclusive('\n') {
        if line.starts_with("## ") || (in_commands_section && line.starts_with("### ")) {
            group.flush_into(&mut out);
            group.in_group = line.starts_with("### ");
            if line.starts_with("## ") {
                in_commands_section = line.trim_end() == "## Commands";
            }
        }
        if in_commands_section && line.starts_with("```") {
            in_fence = !in_fence;
            dropping = false;
        } else if in_commands_section && in_fence {
            if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
                let verb = line.split_whitespace().next().unwrap_or("");
                dropping = !allows(binding, verb);
                group.entries += 1;
                group.kept += usize::from(!dropping);
            }
            if dropping {
                continue;
            }
        }
        if group.in_group {
            group.text.push_str(line);
        } else {
            out.push_str(line);
        }
    }
    group.flush_into(&mut out);
    out
}

/// `kj help` text without house or supervisor verbs (worker view).
#[cfg(test)]
pub(crate) fn without_house_verbs(help: &str) -> String {
    filter_help(help, &ContextToolBinding::default())
}

/// One `### ` group of the command list, held until its end decides
/// whether it is kept.
#[derive(Default)]
struct Group {
    in_group: bool,
    text: String,
    entries: usize,
    kept: usize,
}

impl Group {
    fn flush_into(&mut self, out: &mut String) {
        if self.entries == 0 || self.kept > 0 {
            out.push_str(&self.text);
        }
        *self = Group::default();
    }
}

#[cfg(test)]
mod catalog_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_entry_takes_its_continuation_lines_with_it() {
        let help = "## Commands\n\n```\nledger   list\n         more\nblock    list\nrc       list\n```\n\nRun it.\n";
        let got = without_house_verbs(help);
        assert!(!got.contains("ledger") && !got.contains("more") && !got.contains("rc "), "{got}");
        assert!(got.contains("block    list") && got.contains("Run it."), "{got}");
    }

    #[test]
    fn text_outside_the_command_list_is_kept() {
        let help = "# kj\n\n```\nledger is outside the list\n```\n\n## Commands\n\n```\nledger x\n```\n";
        let got = without_house_verbs(help);
        assert!(got.contains("ledger is outside the list"), "{got}");
        assert!(!got.contains("ledger x"), "{got}");
    }

    #[test]
    fn a_group_left_with_no_entries_is_dropped_with_its_heading() {
        let help = "## Commands\n\n### Work\n\n```\nblock    list\nrc       list\n```\n\n### House\n\n```\nledger   list\n         more\n```\n\n## Next\n\nRun it.\n";
        let got = without_house_verbs(help);
        assert!(got.contains("### Work") && got.contains("block    list"), "{got}");
        assert!(!got.contains("### House") && !got.contains("ledger") && !got.contains("rc "), "{got}");
        assert!(got.contains("## Next\n\nRun it."), "{got}");
        assert_eq!(got.matches("```").count(), 2, "one fence pair remains: {got}");
    }

    #[test]
    fn aliases_follow_their_verb() {
        assert!(!is_house_verb("ctx") && !is_house_verb("ws"));
        assert!(is_supervisor_verb("ledger"));
        assert!(is_house_verb("rc"));
    }
}
