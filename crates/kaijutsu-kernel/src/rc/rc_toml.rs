//! `rc.toml`: what an rc directory declares about itself, read from
//! `/config/rc/<rc_dir>/rc.toml`.
//!
//! ```toml
//! [sessions]
//! placement = "client"
//!
//! [supervise]
//! spawnable = true
//!
//! [input]
//! human_only = true
//! ```
//!
//! The file and each table are optional. Unknown keys refuse, naming the
//! file and the key, so a typo never reads as a default.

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

/// What an rc directory's `rc.toml` declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcDeclaration {
    /// `[sessions] placement`: `Kernel` when the table is absent.
    pub session_placement: SessionPlacement,
    /// `[supervise] spawnable`, when the table is present.
    pub supervise_spawnable: Option<bool>,
    /// Require a person's own input for drift, ping and drive.
    pub human_only: bool,
}

impl Default for RcDeclaration {
    fn default() -> Self {
        Self { session_placement: SessionPlacement::Kernel, supervise_spawnable: None, human_only: false }
    }
}

/// `/config/rc/<rc_dir>/rc.toml`.
pub fn rc_toml_path(rc_dir: &str) -> String {
    format!("{}/{rc_dir}/{RC_TOML}", kaijutsu_types::paths::RC_ROOT)
}

/// Parse `text`, the contents of `path`, as an rc directory declaration.
pub fn parse_rc_toml(path: &str, text: &str) -> Result<RcDeclaration, String> {
    let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        format!("{path} is not valid TOML: {}", e.message())
    })?;
    let mut declaration = RcDeclaration::default();
    for (key, value) in &table {
        match key.as_str() {
            "sessions" => {
                let Some(sessions) = value.as_table() else {
                    return Err(format!("{path}: `sessions` must be a table, `[sessions]`"));
                };
                if let Some(stray) = sessions.keys().find(|k| k.as_str() != "placement") {
                    return Err(format!("{path}: unknown key `sessions.{stray}`; [sessions] accepts only `placement`"));
                }
                declaration.session_placement = match sessions.get("placement") {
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
            "supervise" => declaration.supervise_spawnable = Some(boolean_setting(path, key, value, "spawnable")?),
            "input" => declaration.human_only = boolean_setting(path, key, value, "human_only")?,
            _ => return Err(format!(
                "{path}: unknown key `{key}`; rc.toml accepts only the [sessions], [supervise] and [input] tables"
            )),
        }
    }
    Ok(declaration)
}

fn boolean_setting(path: &str, section: &str, value: &toml::Value, key: &str) -> Result<bool, String> {
    let Some(table) = value.as_table() else {
        return Err(format!("{path}: `{section}` must be a table, `[{section}]`"));
    };
    if let Some(stray) = table.keys().find(|k| k.as_str() != key) {
        return Err(format!("{path}: unknown key `{section}.{stray}`; [{section}] accepts only `{key}`"));
    }
    match table.get(key) {
        Some(toml::Value::Boolean(value)) => Ok(*value),
        Some(other) => Err(format!("{path}: `{section}.{key}` is {other}, and must be `true` or `false`")),
        None => Err(format!("{path}: [{section}] has no `{key}`; write `{key} = true` or `{key} = false`")),
    }
}

/// The session placement `text`, the contents of `path`, declares.
pub fn parse_session_placement(path: &str, text: &str) -> Result<SessionPlacement, String> {
    parse_rc_toml(path, text).map(|declaration| declaration.session_placement)
}

/// The session placement `rc_dir` declares in its `rc.toml`, read from the
/// live rc tree. A missing file is [`SessionPlacement::Kernel`]; any other
/// read failure refuses, never read as a missing file.
pub async fn session_placement(dispatcher: &KjDispatcher, rc_dir: &str) -> Result<SessionPlacement, String> {
    Ok(declaration(dispatcher, rc_dir).await?.session_placement)
}

pub(crate) async fn declaration(dispatcher: &KjDispatcher, rc_dir: &str) -> Result<RcDeclaration, String> {
    use crate::vfs::{VfsError, VfsOps};
    let path = rc_toml_path(rc_dir);
    let bytes = match dispatcher.kernel().vfs().read_all(std::path::Path::new(&path)).await {
        Ok(bytes) => bytes,
        Err(VfsError::NotFound(_)) => return Ok(RcDeclaration::default()),
        Err(e) => return Err(format!("could not read {path}: {e}")),
    };
    let text = String::from_utf8(bytes).map_err(|e| format!("{path} is not valid UTF-8: {e}"))?;
    parse_rc_toml(&path, &text)
}

/// Whether an operator-less supervisor seat may create a character whose
/// rc directory is `rc_dir`, read from the live rc tree.
///
/// A missing file, or one without a `[supervise]` table, keeps the older
/// worker rule: only `actor` is spawnable. A `[supervise]` table decides
/// explicitly. Any read or parse error refuses (fails closed).
pub async fn supervise_spawnable(dispatcher: &KjDispatcher, rc_dir: &str) -> Result<bool, String> {
    let declaration = declaration(dispatcher, rc_dir).await?;
    Ok(declaration.supervise_spawnable.unwrap_or(rc_dir == "actor"))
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

    #[test]
    fn supervise_declarations_parse_true_false_and_coexist_with_sessions() {
        assert_eq!(
            parse_rc_toml(PATH, "[supervise]\nspawnable = true\n"),
            Ok(RcDeclaration { session_placement: SessionPlacement::Kernel, supervise_spawnable: Some(true), human_only: false })
        );
        assert_eq!(
            parse_rc_toml(PATH, "[supervise]\nspawnable = false\n"),
            Ok(RcDeclaration { session_placement: SessionPlacement::Kernel, supervise_spawnable: Some(false), human_only: false })
        );
        let both = "[sessions]\nplacement = \"client\"\n[supervise]\nspawnable = true\n";
        assert_eq!(
            parse_rc_toml(PATH, both),
            Ok(RcDeclaration { session_placement: SessionPlacement::Client, supervise_spawnable: Some(true), human_only: false })
        );
        assert_eq!(parse_session_placement(PATH, both), Ok(SessionPlacement::Client));
        assert_eq!(
            parse_session_placement(PATH, "[supervise]\nspawnable = true\n"),
            Ok(SessionPlacement::Kernel)
        );
    }

    #[test]
    fn human_only_accepts_only_an_explicit_boolean() {
        for value in ["true", "false"] {
            let text = format!("[input]\nhuman_only = {value}\n[supervise]\nspawnable = false\n");
            assert_eq!(parse_rc_toml(PATH, &text).unwrap().human_only, value == "true", "{text}");
        }
        for (text, key) in [
            ("input = true", "`input`"), ("[input]", "`human_only`"),
            ("[input]\nhuman_only = 'true'", "`input.human_only`"),
            ("[input]\nhuman_only = false\nother = true", "`input.other`"),
        ] {
            let error = parse_rc_toml(PATH, text).expect_err(text);
            assert!(error.contains(key) && error.contains(PATH), "{error}");
        }
    }

    #[test]
    fn supervise_declarations_fail_closed_naming_file_and_key() {
        for (text, key) in [
            ("[supervise]\n", "`spawnable`"),
            ("[supervise]\nspawnable = \"yes\"\n", "`supervise.spawnable`"),
            ("[supervise]\nspawnable = 1\n", "`supervise.spawnable`"),
            ("[supervise]\nspawnable = true\nmode = \"x\"\n", "`supervise.mode`"),
            ("[supervise]\nspawnable = true\n[other]\nvalue = 1\n", "`other`"),
            ("supervise = true\n", "`supervise`"),
        ] {
            let error = parse_rc_toml(PATH, text).expect_err(text);
            assert!(error.contains(PATH), "{text:?}: {error}");
            assert!(error.contains(key), "{text:?} names {key}: {error}");
        }
    }

    #[tokio::test]
    async fn supervise_spawnable_reads_the_live_tree_and_falls_back_to_actor() {
        use crate::kj::test_helpers::{install_rc_script_file, test_dispatcher_rc};
        use crate::vfs::VfsOps;
        let d = test_dispatcher_rc().await;
        assert_eq!(supervise_spawnable(&d, "actor").await, Ok(true));
        assert_eq!(supervise_spawnable(&d, "coder").await, Ok(true));
        assert_eq!(supervise_spawnable(&d, "reviewer").await, Ok(true));
        assert_eq!(supervise_spawnable(&d, "supervisor").await, Ok(false));

        install_rc_script_file(&d, "/config/rc/custom-on/rc.toml", "[supervise]\nspawnable = true\n").await;
        assert_eq!(supervise_spawnable(&d, "custom-on").await, Ok(true));
        install_rc_script_file(&d, "/config/rc/custom-off/rc.toml", "[supervise]\nspawnable = false\n").await;
        assert_eq!(supervise_spawnable(&d, "custom-off").await, Ok(false));
        install_rc_script_file(&d, "/config/rc/sessions-only/rc.toml", "[sessions]\nplacement = \"client\"\n").await;
        assert_eq!(supervise_spawnable(&d, "sessions-only").await, Ok(false));

        install_rc_script_file(&d, "/config/rc/bad/rc.toml", "[supervise]\nspawnable = \"yes\"\n").await;
        let error = supervise_spawnable(&d, "bad").await.expect_err("malformed rc.toml must fail closed");
        assert!(error.contains("/config/rc/bad/rc.toml") && error.contains("supervise.spawnable"), "{error}");

        // Backward compatibility: actor without rc.toml is still spawnable.
        d.kernel().vfs().unlink(std::path::Path::new("/config/rc/actor/rc.toml")).await.unwrap();
        assert_eq!(supervise_spawnable(&d, "actor").await, Ok(true));
    }
}
