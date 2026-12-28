//! Backend definitions for `kaijutsu-acp sidecar`.
//!
//! Each backend maps a stock ACP coding agent (`agy`, `claude-agent-acp`, or a
//! custom command) to its Kaijutsu session identity, ledger namespace, env
//! scrubbing policy, subscription guard, and `_meta` orientation contract.

use std::path::Path;

use agent_client_protocol::v1::schema::{InitializeResponse, Meta, NewSessionResponse};
use anyhow::{Result, bail};
use clap::ValueEnum;
use kaijutsu_types::ContextId;
use serde_json::{Value, json};

/// Supported ACP sidecar agent backends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum BackendKind {
    /// Google Antigravity (`agy acp`, Google AI Ultra).
    #[default]
    Agy,
    /// Claude Agent ACP (`@agentclientprotocol/claude-agent-acp`, Claude Pro/Max).
    Claude,
    /// Arbitrary ACP v1 agent passed after `--`.
    Custom,
}

/// Static policy and identity contract for one sidecar backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendSpec {
    pub kind: BackendKind,
    /// `SessionAttach.agent` and `kaijutsu-mcp --agent`.
    pub agent: &'static str,
    /// `kj session gate-tool --instance`.
    pub instance: &'static str,
    /// `kj session settle-turn --provider`.
    pub provider: &'static str,
    /// Default session mode requested when `--mode` is omitted.
    pub default_mode: Option<&'static str>,
    /// Environment variables removed from the child process unless `--allow-api-key-env` is set.
    pub scrub_env: &'static [&'static str],
    /// Whether to require `_meta.antigravity.tier` when the agent reports Antigravity.
    pub require_antigravity_tier: bool,
}

impl BackendKind {
    pub const fn spec(self) -> BackendSpec {
        match self {
            BackendKind::Agy => BackendSpec {
                kind: BackendKind::Agy,
                agent: "agy-acp",
                instance: "agy",
                provider: "agy-acp",
                default_mode: Some("auto"),
                scrub_env: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                require_antigravity_tier: true,
            },
            BackendKind::Claude => BackendSpec {
                kind: BackendKind::Claude,
                agent: "claude-acp",
                instance: "claude",
                provider: "claude-acp",
                default_mode: Some("acceptEdits"),
                scrub_env: &["ANTHROPIC_API_KEY"],
                require_antigravity_tier: false,
            },
            BackendKind::Custom => BackendSpec {
                kind: BackendKind::Custom,
                agent: "acp-sidecar",
                instance: "acp",
                provider: "custom-acp",
                default_mode: None,
                scrub_env: &["GEMINI_API_KEY", "GOOGLE_API_KEY", "ANTHROPIC_API_KEY"],
                require_antigravity_tier: false,
            },
        }
    }
}

impl BackendSpec {
    /// Resolve the argv used to launch the child ACP agent process.
    pub fn resolve_command(&self, explicit: &[String], add_dirs: &[String]) -> Result<Vec<String>> {
        if !explicit.is_empty() {
            if !add_dirs.is_empty() {
                bail!(
                    "--add-dir cannot be combined with an explicit `-- <agent_cmd>`; \
                     pass directory flags directly in `<agent_cmd>`"
                );
            }
            return Ok(explicit.to_vec());
        }
        match self.kind {
            BackendKind::Agy => {
                let mut cmd = vec![
                    "agy".to_string(),
                    "acp".to_string(),
                    "--sandbox".to_string(),
                    "--disable-telemetry".to_string(),
                    "--include-default-customizations=false".to_string(),
                ];
                for dir in add_dirs {
                    cmd.push("--add-dir".to_string());
                    cmd.push(dir.clone());
                }
                Ok(cmd)
            }
            BackendKind::Claude => {
                if on_path("claude-agent-acp") {
                    Ok(vec!["claude-agent-acp".to_string()])
                } else {
                    Ok(vec![
                        "npx".to_string(),
                        "--yes".to_string(),
                        "@agentclientprotocol/claude-agent-acp".to_string(),
                    ])
                }
            }
            BackendKind::Custom => {
                bail!("--backend custom requires an agent command after `--` (for example: `-- /work/my-acp-agent`)");
            }
        }
    }

    /// Build `NewSessionRequest._meta` for orientation and hook isolation.
    pub fn build_new_session_meta(
        &self,
        init_resp: &InitializeResponse,
        seat_card: &str,
        add_dirs: &[String],
    ) -> Option<Meta> {
        let value = match self.kind {
            BackendKind::Agy => {
                let has_append = |meta: Option<&Meta>| {
                    meta.and_then(|m| m.get("antigravity"))
                        .and_then(|agy| agy.get("systemPrompt"))
                        .and_then(|sp| sp.get("append"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                };
                let supports_append = has_append(init_resp.agent_capabilities.meta.as_ref())
                    || has_append(init_resp.meta.as_ref());
                if !supports_append {
                    return None;
                }
                json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": seat_card,
                        }
                    }
                })
            }
            BackendKind::Claude => {
                let mut options = serde_json::Map::new();
                options.insert("settingSources".to_string(), json!([]));
                if !add_dirs.is_empty() {
                    options.insert("additionalDirectories".to_string(), json!(add_dirs));
                }
                json!({
                    "systemPrompt": {
                        "append": seat_card,
                    },
                    "claudeCode": {
                        "options": options,
                    }
                })
            }
            BackendKind::Custom => return None,
        };
        value.as_object().cloned()
    }

    /// Verify subscription billing protection after `session/new`.
    ///
    /// When `--allow-api-key-env` is false and `require_antigravity_tier` is
    /// set (`--backend agy`), require `_meta.antigravity.tier` to be an object
    /// unconditionally so the sidecar fails loudly even if `agentInfo` is
    /// omitted or renamed.
    pub fn verify_subscription_tier(
        &self,
        init_resp: &InitializeResponse,
        new_session_resp: &NewSessionResponse,
        allow_api_key_env: bool,
    ) -> Result<()> {
        let _ = init_resp;
        if allow_api_key_env || !self.require_antigravity_tier {
            return Ok(());
        }
        let has_tier_object = new_session_resp
            .meta
            .as_ref()
            .and_then(|meta| meta.get("antigravity"))
            .and_then(|agy| agy.get("tier"))
            .is_some_and(Value::is_object);
        if !has_tier_object {
            bail!(
                "refusing to run Antigravity ACP without a subscription tier in `_meta.antigravity.tier` \
                 (sign in with your subscription, or pass --allow-api-key-env to override)"
            );
        }
        Ok(())
    }
}

/// Resolve the stable Kaijutsu session ID for this sidecar.
///
/// Order: explicit `--session`, else `{host}:{label}` when `--label` is set
/// (or `{label}` if the host name is unavailable), else a fresh UUID v4.
pub fn resolve_session_id(explicit: Option<&str>, label: Option<&str>, host: Option<&str>) -> String {
    if let Some(session) = explicit.filter(|s| !s.is_empty()) {
        return session.to_string();
    }
    if let Some(label) = label.filter(|l| !l.is_empty()) {
        if let Some(host) = host.filter(|h| !h.is_empty()) {
            return format!("{host}:{label}");
        }
        return label.to_string();
    }
    uuid::Uuid::new_v4().to_string()
}

/// Build the orientation card appended to the agent's system prompt via ACP `_meta`.
pub fn seat_orientation_card(
    context_id: ContextId,
    label: &str,
    character: Option<&str>,
    host: Option<&str>,
    cwd: &Path,
    backend: &BackendSpec,
    add_dirs: &[String],
    prior_tail: Option<&str>,
) -> String {
    let performer = character.unwrap_or("connection default");
    let host_name = host.unwrap_or("unknown");
    let add_dirs_line = if add_dirs.is_empty() {
        String::new()
    } else {
        format!("add_dirs: {}\n", add_dirs.join(", "))
    };
    let tail_section = match prior_tail.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tail) => format!(
            "\n<prior_context_tail>\n\
             Recent context exchanges before this sidecar process attached (use `kj block list` / `kj block cat` in `kaijutsu` MCP `shell` for older history):\n\
             {tail}\n\
             </prior_context_tail>"
        ),
        None => String::new(),
    };
    format!(
        "<kaijutsu_sidecar>\n\
         context_id: {}\n\
         label: {label}\n\
         character: {performer}\n\
         backend: {}\n\
         host: {host_name}\n\
         cwd: {}\n\
         {add_dirs_line}\
         \n\
         You are connected 1:1 to this Kaijutsu context.\n\
         Workspace edits, reads, and builds run on the sidecar host `{host_name}` in `{}`.\n\
         The `kaijutsu` MCP `shell` tool executes kaish and `kj` on the Kaijutsu kernel.\n\
         Use `kaijutsu` MCP `shell` for `kj` coordination (`kj context status`, `kj drift`, `kj ledger`, `kj board`).\n\
         Do not rely on interactive hook scripts; tool escalations route through Kaijutsu's approval ledger as `{}.<tool>`.{tail_section}\n\
         </kaijutsu_sidecar>",
        context_id.to_hex(),
        backend.agent,
        cwd.display(),
        cwd.display(),
        backend.instance,
    )
}

/// True when `bin` resolves to an executable file on `$PATH`.
pub fn on_path(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::v1::schema::{Implementation, SessionId};

    #[test]
    fn backend_specs_match_contract() {
        let agy = BackendKind::Agy.spec();
        assert_eq!(agy.agent, "agy-acp");
        assert_eq!(agy.instance, "agy");
        assert_eq!(agy.provider, "agy-acp");
        assert_eq!(agy.default_mode, Some("auto"));
        assert_eq!(agy.scrub_env, &["GEMINI_API_KEY", "GOOGLE_API_KEY"]);

        let claude = BackendKind::Claude.spec();
        assert_eq!(claude.agent, "claude-acp");
        assert_eq!(claude.instance, "claude");
        assert_eq!(claude.provider, "claude-acp");
        assert_eq!(claude.default_mode, Some("acceptEdits"));
        assert_eq!(claude.scrub_env, &["ANTHROPIC_API_KEY"]);

        let custom = BackendKind::Custom.spec();
        assert_eq!(custom.agent, "acp-sidecar");
        assert_eq!(custom.instance, "acp");
        assert_eq!(custom.provider, "custom-acp");
        assert_eq!(custom.default_mode, None);
        assert_eq!(
            custom.scrub_env,
            &["GEMINI_API_KEY", "GOOGLE_API_KEY", "ANTHROPIC_API_KEY"]
        );
    }

    #[test]
    fn custom_backend_requires_explicit_command() {
        let err = BackendKind::Custom.spec().resolve_command(&[], &[]).unwrap_err();
        assert!(err.to_string().contains("--backend custom"));
        let cmd = BackendKind::Custom
            .spec()
            .resolve_command(&["/work/my-agent".into(), "--flag".into()], &[])
            .unwrap();
        assert_eq!(cmd, vec!["/work/my-agent", "--flag"]);
        let conflict = BackendKind::Agy
            .spec()
            .resolve_command(&["/work/my-agent".into()], &["/work/src".into()])
            .unwrap_err();
        assert!(conflict.to_string().contains("--add-dir"));
    }

    #[test]
    fn agy_default_command_sets_isolation_flags() {
        let cmd = BackendKind::Agy.spec().resolve_command(&[], &[]).unwrap();
        assert_eq!(
            cmd,
            vec![
                "agy",
                "acp",
                "--sandbox",
                "--disable-telemetry",
                "--include-default-customizations=false"
            ]
        );
        let with_dirs = BackendKind::Agy
            .spec()
            .resolve_command(&[], &["/work/src".into(), "/work/notes".into()])
            .unwrap();
        assert_eq!(
            with_dirs,
            vec![
                "agy",
                "acp",
                "--sandbox",
                "--disable-telemetry",
                "--include-default-customizations=false",
                "--add-dir",
                "/work/src",
                "--add-dir",
                "/work/notes",
            ]
        );
    }

    #[test]
    fn session_id_prefers_explicit_then_host_label_then_uuid() {
        assert_eq!(
            resolve_session_id(Some("sid-1"), Some("lbl"), Some("host-a")),
            "sid-1"
        );
        assert_eq!(resolve_session_id(None, Some("lbl"), Some("host-a")), "host-a:lbl");
        assert_eq!(resolve_session_id(None, Some("lbl"), None), "lbl");
        let generated = resolve_session_id(None, None, Some("host-a"));
        assert!(uuid::Uuid::parse_str(&generated).is_ok());
    }

    #[test]
    fn agy_meta_and_tier_check() {
        let spec = BackendKind::Agy.spec();
        let init_with_append = InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("Antigravity ACP Server", "1.0"))
            .meta(
                json!({"antigravity": {"systemPrompt": {"append": true}}})
                    .as_object()
                    .cloned(),
            );
        let meta = spec
            .build_new_session_meta(&init_with_append, "card text", &[])
            .expect("agy append meta");
        assert_eq!(meta["antigravity"]["systemPrompt"]["append"], "card text");

        let init_no_append = InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("Antigravity ACP Server", "1.0"));
        assert!(spec.build_new_session_meta(&init_no_append, "card text", &[]).is_none());

        let caps = agent_client_protocol::v1::schema::AgentCapabilities::default().meta(
            json!({"antigravity": {"systemPrompt": {"append": true}}})
                .as_object()
                .cloned(),
        );
        let init_caps_append = InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("Antigravity ACP Server", "1.6.4"))
            .agent_capabilities(caps);
        let caps_meta = spec
            .build_new_session_meta(&init_caps_append, "card via caps", &[])
            .expect("agy agentCapabilities.meta append");
        assert_eq!(caps_meta["antigravity"]["systemPrompt"]["append"], "card via caps");

        let extra_dirs = vec!["/work/src".to_string(), "/work/notes".to_string()];
        let card_with_tail = seat_orientation_card(
            ContextId::new(),
            "agy-test",
            Some("gemini"),
            Some("host-a"),
            Path::new("/work/repo"),
            &spec,
            &extra_dirs,
            Some("[user] hi\n\n[model] hello"),
        );
        assert!(card_with_tail.contains("add_dirs: /work/src, /work/notes\n"));
        assert!(card_with_tail.contains("<prior_context_tail>"));
        assert!(card_with_tail.contains("[model] hello"));

        let resp_no_tier = NewSessionResponse::new(SessionId::new("s1"));
        assert!(spec.verify_subscription_tier(&init_with_append, &resp_no_tier, false).is_err());
        assert!(spec.verify_subscription_tier(&init_with_append, &resp_no_tier, true).is_ok());

        let init_no_info = InitializeResponse::new(ProtocolVersion::V1);
        assert!(spec.verify_subscription_tier(&init_no_info, &resp_no_tier, false).is_err());

        let resp_with_tier = NewSessionResponse::new(SessionId::new("s1")).meta(
            json!({"antigravity": {"tier": {"name": "ultra"}}})
                .as_object()
                .cloned(),
        );
        assert!(spec.verify_subscription_tier(&init_with_append, &resp_with_tier, false).is_ok());
    }

    #[test]
    fn claude_meta_isolates_setting_sources() {
        let spec = BackendKind::Claude.spec();
        let init = InitializeResponse::new(ProtocolVersion::V1);
        let meta = spec.build_new_session_meta(&init, "seat info", &[]).expect("claude meta");
        assert_eq!(meta["systemPrompt"]["append"], "seat info");
        assert_eq!(meta["claudeCode"]["options"]["settingSources"], json!([]));
        assert!(meta["claudeCode"]["options"].get("additionalDirectories").is_none());

        let with_dirs = spec
            .build_new_session_meta(&init, "seat info", &["/work/src".to_string()])
            .expect("claude meta with dirs");
        assert_eq!(
            with_dirs["claudeCode"]["options"]["additionalDirectories"],
            json!(["/work/src"])
        );
    }
}
