//! `rc.toml`: what an rc directory declares about itself, read from
//! `/config/rc/<rc_dir>/rc.toml`.
//!
//! ```toml
//! [sessions]
//! placement = "client"
//! ```
//!
//! The file is optional. Only `[sessions] placement = "client"` is known;
//! anything else refuses, naming the file and the key, so a typo never reads
//! as the kernel placement.

use crate::kj::KjDispatcher;

/// The file name under an rc directory.
pub const RC_TOML: &str = "rc.toml";

/// Where `kj session attach` places a new session context performed under
/// an rc directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPlacement {
    /// No declaration: the kernel runs the context's turns, as before.
    Kernel,
    /// `[sessions] placement = "client"`: an external client drives it.
    Client,
}

/// `/config/rc/<rc_dir>/rc.toml`.
pub fn rc_toml_path(rc_dir: &str) -> String {
    format!("{}/{rc_dir}/{RC_TOML}", kaijutsu_types::paths::RC_ROOT)
}

/// The session placement `text`, the contents of `path`, declares.
pub fn parse_session_placement(path: &str, text: &str) -> Result<SessionPlacement, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        format!("{path} is not valid TOML: {}", e.message())
    })?;
    let mut placement = SessionPlacement::Kernel;
    for (key, value) in &table {
        if key != "sessions" {
            return Err(format!("{path}: unknown key `{key}`; rc.toml accepts only the [sessions] table"));
        }
        let Some(sessions) = value.as_table() else {
            return Err(format!("{path}: `sessions` must be a table, `[sessions]`"));
        };
        if let Some(stray) = sessions.keys().find(|k| k.as_str() != "placement") {
            return Err(format!("{path}: unknown key `sessions.{stray}`; [sessions] accepts only `placement`"));
        }
        placement = match sessions.get("placement") {
            Some(toml::Value::String(value)) if value == "client" => SessionPlacement::Client,
            Some(other) => return Err(format!(
                "{path}: `sessions.placement` is {other}, and the only value is \"client\"; \
                 remove the [sessions] table for kernel placement"
            )),
            None => return Err(format!(
                "{path}: [sessions] has no `placement`; write `placement = \"client\"`, \
                 or remove the [sessions] table for kernel placement"
            )),
        };
    }
    Ok(placement)
}

/// The session placement `rc_dir` declares in its `rc.toml`, read from the
/// live rc tree. A missing file is [`SessionPlacement::Kernel`]; any other
/// read failure refuses, never read as a missing file.
pub async fn session_placement(dispatcher: &KjDispatcher, rc_dir: &str) -> Result<SessionPlacement, String> {
    use crate::vfs::{VfsError, VfsOps};
    let path = rc_toml_path(rc_dir);
    let bytes = match dispatcher.kernel().vfs().read_all(std::path::Path::new(&path)).await {
        Ok(bytes) => bytes,
        Err(VfsError::NotFound(_)) => return Ok(SessionPlacement::Kernel),
        Err(e) => return Err(format!("could not read {path}: {e}")),
    };
    let text = String::from_utf8(bytes).map_err(|e| format!("{path} is not valid UTF-8: {e}"))?;
    parse_session_placement(&path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/config/rc/dual/rc.toml";

    #[test]
    fn no_declaration_is_kernel_placement() {
        assert_eq!(parse_session_placement(PATH, ""), Ok(SessionPlacement::Kernel));
        assert_eq!(parse_session_placement(PATH, "# nothing declared\n"), Ok(SessionPlacement::Kernel));
    }

    #[test]
    fn a_client_declaration_is_client_placement() {
        assert_eq!(parse_session_placement(PATH, "[sessions]\nplacement = \"client\"\n"), Ok(SessionPlacement::Client));
    }

    /// Falsified by ignoring unknown keys or reading a bad value as the
    /// kernel placement.
    #[test]
    fn anything_else_refuses_naming_the_file_and_key() {
        for (text, key) in [
            ("[session]\nplacement = \"client\"\n", "`session`"),
            ("placement = \"client\"\n", "`placement`"),
            ("[sessions]\nplacement = \"client\"\nmodel = \"x\"\n", "`sessions.model`"),
            ("[sessions]\nplacement = \"native\"\n", "`sessions.placement`"),
            ("[sessions]\nplacement = true\n", "`sessions.placement`"),
            ("[sessions]\n", "`placement`"),
            ("sessions = \"client\"\n", "`sessions`"),
            ("[sessions\n", "TOML"),
        ] {
            let error = parse_session_placement(PATH, text).expect_err(text);
            assert!(error.contains(PATH), "{text:?}: {error}");
            assert!(error.contains(key), "{text:?} names {key}: {error}");
        }
    }
}
