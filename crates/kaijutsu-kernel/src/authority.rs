//! Character authority files (`docs/character-authority.md`).
//!
//! `<rc root>/<character>/authority.toml` names, per placement, the grants a
//! context of that character may hold. The kernel reads it from the host and
//! enforces it at every check; no context or `kj` verb reads or writes it.

use serde::Deserialize;

use crate::kernel_db::ContextPlacement;
use crate::mcp::ContextToolBinding;

/// The file name, directly under the character's directory in the rc root.
pub const AUTHORITY_FILE: &str = "authority.toml";

/// One placement's grants, parsed into bindings.
#[derive(Debug, Clone)]
pub struct PlacementAuthority {
    /// What a new context of this placement is given.
    pub grants: ContextToolBinding,
    /// The most any context of this placement may hold: `grants` plus every
    /// `optional` entry. An optional entry still needs the operator to turn it
    /// on for one context.
    pub ceiling: ContextToolBinding,
}

/// A parsed authority file. A placement without a table is unsupported.
#[derive(Debug, Clone)]
pub struct AuthorityFile {
    pub native: Option<PlacementAuthority>,
    pub client: Option<PlacementAuthority>,
}

impl AuthorityFile {
    pub fn for_placement(&self, placement: ContextPlacement) -> Option<&PlacementAuthority> {
        match placement {
            ContextPlacement::Kernel => self.native.as_ref(),
            ContextPlacement::Client => self.client.as_ref(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    version: u32,
    native: Option<RawPlacement>,
    client: Option<RawPlacement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlacement {
    grants: Vec<String>,
    #[serde(default)]
    optional: Vec<String>,
}

/// Parse an authority file. Every entry must parse as a `kj binding allow`
/// capability; anything unknown refuses the whole file.
pub fn parse(text: &str) -> Result<AuthorityFile, String> {
    let raw: RawFile = toml::from_str(text).map_err(|e| format!("authority file: {e}"))?;
    if raw.version != 1 {
        return Err(format!("authority file: version {} is not supported; expected 1", raw.version));
    }
    let placement = |name: &str, raw: Option<RawPlacement>| -> Result<Option<PlacementAuthority>, String> {
        let Some(raw) = raw else { return Ok(None) };
        let mut grants = ContextToolBinding::new();
        let mut ceiling = ContextToolBinding::new();
        for (list, optional) in [(&raw.grants, false), (&raw.optional, true)] {
            for entry in list {
                let cap = crate::kj::binding::parse_capability(entry)
                    .map_err(|e| format!("authority file: [{name}] '{entry}': {e}"))?;
                if !optional {
                    grants.grant(cap.clone());
                }
                ceiling.grant(cap);
            }
        }
        Ok(Some(PlacementAuthority { grants, ceiling }))
    };
    Ok(AuthorityFile { native: placement("native", raw.native)?, client: placement("client", raw.client)? })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{Capability, InstanceId};

    const CLAUDE: &str = r#"
version = 1

[native]
grants = ["facade:shell", "drift"]
optional = ["exec"]

[client]
grants = ["*", "cc"]
"#;

    #[test]
    fn each_placement_parses_into_grants_and_a_ceiling() {
        let file = parse(CLAUDE).unwrap();
        let native = file.for_placement(ContextPlacement::Kernel).unwrap();
        assert!(native.grants.allows(&Capability::Facade("shell".into())));
        assert!(native.grants.allows(&Capability::Drift));
        assert!(!native.grants.allows(&Capability::Exec), "optional is not granted");
        assert!(native.ceiling.allows(&Capability::Exec), "optional is under the ceiling");
        assert!(!native.ceiling.allows(&Capability::Cc));

        let client = file.for_placement(ContextPlacement::Client).unwrap();
        assert!(client.grants.allows(&Capability::Cc));
        assert!(client.grants.allows(&Capability::Instance(InstanceId::new("builtin.file"))));
        assert!(!client.grants.allows(&Capability::Drive), "`*` implies no authority");
    }

    #[test]
    fn a_missing_table_leaves_that_placement_unsupported() {
        let file = parse("version = 1\n[native]\ngrants = []\n").unwrap();
        assert!(file.for_placement(ContextPlacement::Kernel).is_some());
        assert!(file.for_placement(ContextPlacement::Client).is_none());
    }

    #[test]
    fn anything_unknown_refuses_the_whole_file() {
        for (text, needle) in [
            ("version = 2\n", "version 2"),
            ("version = 1\n[native]\ngrants = [\"\"]\n", "[native] ''"),
            ("version = 1\n[native]\ngrants = []\nextra = 1\n", "unknown field"),
            ("version = 1\n[hosted]\ngrants = []\n", "unknown field"),
            ("[native]\ngrants = []\n", "version"),
            ("version = 1\n[client]\noptional = [\"exec\"]\n", "grants"),
        ] {
            let err = parse(text).unwrap_err();
            assert!(err.contains(needle), "{text:?}: {err}");
        }
    }
}
