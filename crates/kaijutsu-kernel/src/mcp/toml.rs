//! `mcp.toml` → `Vec<McpServerConfig>` loader.
//!
//! Rebuilt from the deleted `mcp_config.rs` (see `git show
//! cc5cb05a^:crates/kaijutsu-kernel/src/mcp_config.rs` — the commit that ripped
//! out the old pool wholesale) and adapted to the `McpServerConfig`
//! (`mcp/servers/external.rs`):
//!
//! - Dropped the `fork` field. mcp.toml's header comment documented a
//!   "share"/"instance"/"exclude" fork behavior that was never wired to
//!   anything — `McpServerConfig` never carried a `fork_mode`, and nothing
//!   read `McpForkMode` outside the deleted pool. Rather than resurrect
//!   vestigial config, both the doc comment (`assets/defaults/mcp.toml`) and
//!   this loader drop it. If per-context fork behavior for external servers
//!   is wanted later, it's a fresh design against the current
//!   `ContextToolBinding` model, not a resurrection of the old enum.
//! - Added `call_timeout_ms`, the per-server `InstancePolicy::call_timeout`
//!   override (a kaibo consultation
//!   commonly runs 5-15 minutes, well past the kernel-wide 120s default).
//!
//! ## Two failure tiers
//!
//! Matches this project's "loud, not silent" doctrine (CLAUDE.md):
//!
//! - **Whole-file** parse failure (bad TOML syntax, or a field with a shape
//!   `serde`/`toml` can't coerce at all) is the caller's problem —
//!   `load_mcp_config_toml` returns `Err` and callers fall back to the
//!   embedded default, loudly logged (mirrors
//!   `kaijutsu-server::rpc::initialize_kernel_models`'s handling of
//!   `models.toml`).
//! - **Per-entry** semantic failure (stdio transport with no `command`,
//!   streamable_http with no `url`, an unrecognized `transport` string) does
//!   NOT fail the whole file — the entry is dropped from `servers` and a
//!   human-readable reason lands in `warnings`. One malformed
//!   `[servers.X]` table must not take every other configured server down
//!   with it, but it must never vanish silently either — callers are
//!   expected to log every warning at error level.
//!
//! An `env` value that names a source it cannot resolve is the second tier:
//! that one server is dropped with a reason, so a missing key file never
//! launches a server with a blank credential and never takes its neighbors
//! down. Sources resolve here, at load — a running server keeps the
//! environment it was spawned with, exactly as it does for a literal.

use std::collections::{BTreeMap, HashMap};

use super::oauth::{McpOAuthConfig, RESERVED_AUTH_PARAMS};
use super::servers::external::{DEFAULT_UNIX_SOCKET_URL, McpServerConfig, McpTransport};
use crate::secret_source::{read_secret_env, read_secret_file};

/// Outcome of parsing `mcp.toml`: the servers that parsed clean, plus a
/// warning per entry that was dropped for being individually malformed.
/// `McpServerConfig` doesn't derive `PartialEq` (nothing upstream of this
/// module compared configs before now), so this type doesn't either — tests
/// compare individual fields (`name`, `command`, `transport`, …) instead of
/// whole-struct/whole-`Vec` equality.
#[derive(Debug, Clone, Default)]
pub struct McpConfigLoad {
    pub servers: Vec<ParsedServer>,
    pub warnings: Vec<String>,
    /// Structured counterpart to `warnings`, one entry per dropped
    /// `[servers.X]` table. `warnings` is free text for logging;
    /// `invalid` exists so a caller that needs to know *which* server
    /// failed and *why* — `kj mcp list`, `Broker::external_mcp_failures`
    /// via `reconcile_with_toml` — doesn't have to string-match log lines.
    /// Before this field existed, a malformed entry was dropped here and
    /// never reached either of those, so it simply vanished instead of
    /// showing up as a failed server (CLAUDE.md: silent fallbacks are a
    /// mistake).
    pub invalid: Vec<InvalidServer>,
    /// What the file configures, for the system prompt: each enabled entry
    /// with a usable name, shape and `description`. An entry whose `env`,
    /// `headers` or `oauth` value is refused or does not resolve is here too.
    pub catalog: ServerCatalog,
}

/// External server names, each with its `description`.
pub type ServerCatalog = BTreeMap<String, Option<String>>;

/// One entry from `mcp.toml` that failed to parse semantically (missing
/// `command`, unrecognized `transport`, …) — the structured (name, reason)
/// pair callers surface as an explicitly FAILED server rather than letting
/// it silently disappear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidServer {
    pub name: String,
    pub reason: String,
}

/// A cleanly-parsed `[servers.X]` entry. Alias kept distinct from
/// `McpServerConfig` at call sites for readability — it's the same type.
pub type ParsedServer = McpServerConfig;

mod toml_types {
    use serde::Deserialize;
    use std::collections::HashMap;

    #[derive(Deserialize)]
    pub struct McpToml {
        #[serde(default)]
        pub servers: HashMap<String, ServerToml>,
    }

    #[derive(Deserialize)]
    pub struct ServerToml {
        #[serde(default = "super::default_true")]
        pub enabled: bool,

        #[serde(default)]
        pub command: Option<String>,

        #[serde(default)]
        pub args: Vec<String>,

        /// Raw, unresolved: a value is either a literal string or a
        /// one-key source table. `resolve_env_value` interprets it.
        #[serde(default)]
        pub env: HashMap<String, toml::Value>,

        /// Extra HTTP headers, `streamable_http` only. Values follow the
        /// same literal-or-source rule as `env`.
        #[serde(default)]
        pub headers: HashMap<String, toml::Value>,

        #[serde(default)]
        pub cwd: Option<String>,

        #[serde(default = "super::default_transport")]
        pub transport: String,

        #[serde(default)]
        pub url: Option<String>,

        #[serde(default)]
        pub socket: Option<String>,

        #[serde(default)]
        pub call_timeout_ms: Option<u64>,

        /// What the server is for, shown to models bound to it.
        #[serde(default)]
        pub description: Option<String>,

        /// Raw: `true`/`false`, or a `[servers.X.oauth]` table.
        /// `parse_oauth` interprets it.
        #[serde(default)]
        pub oauth: Option<toml::Value>,
    }
}

/// The longest `description` a server entry may carry, in chars.
const DESCRIPTION_MAX_CHARS: usize = 120;

/// A `description` is one short line of the system prompt.
fn check_description(description: &str) -> Result<(), String> {
    if description.trim().is_empty() {
        Err("'description' is empty".to_string())
    } else if description.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        Err("'description' must be one line without control characters".to_string())
    } else if description.chars().count() > DESCRIPTION_MAX_CHARS {
        Err(format!("'description' is over {DESCRIPTION_MAX_CHARS} characters"))
    } else {
        Ok(())
    }
}

/// Whether `name` can name an MCP server: it is written into instance ids,
/// refusals and the system prompt.
pub(crate) fn server_name_usable(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.chars().any(char::is_control)
}

fn default_true() -> bool {
    true
}

fn default_transport() -> String {
    "stdio".into()
}

/// Parse an `mcp.toml` string into servers + per-entry warnings.
///
/// `Err` only for whole-file failures (bad TOML syntax or a field whose shape
/// `serde` can't coerce — e.g. `args` given as a string instead of an array).
pub fn load_mcp_config_toml(content: &str) -> Result<McpConfigLoad, String> {
    let raw: toml_types::McpToml =
        toml::from_str(content).map_err(|e| format!("mcp.toml parse error: {e}"))?;

    let mut names: Vec<&String> = raw.servers.keys().collect();
    names.sort(); // deterministic order — HashMap iteration isn't, and both
    // `kj mcp list` and tests depend on stable ordering.

    let mut servers = Vec::new();
    let mut warnings = Vec::new();
    let mut invalid = Vec::new();
    let mut catalog = ServerCatalog::new();

    for name in names {
        let srv = &raw.servers[name];
        if !srv.enabled {
            continue;
        }

        if !server_name_usable(name) {
            let reason = "the server name must be non-empty, without surrounding whitespace or \
                          control characters"
                .to_string();
            warnings.push(format!("server {name:?}: {reason} — skipped"));
            invalid.push(InvalidServer { name: name.clone(), reason });
            continue;
        }

        let transport = match srv.transport.as_str() {
            "stdio" => McpTransport::Stdio,
            "streamable_http" => McpTransport::StreamableHttp,
            "unix_socket" => McpTransport::UnixSocket,
            other => {
                let reason = format!(
                    "unrecognized transport '{other}' (expected 'stdio', 'streamable_http', or 'unix_socket')"
                );
                warnings.push(format!("server '{name}': {reason} — skipped"));
                invalid.push(InvalidServer { name: name.clone(), reason });
                continue;
            }
        };

        match transport {
            McpTransport::Stdio => {
                let command = srv.command.as_deref().unwrap_or("").trim();
                if command.is_empty() {
                    let reason = "stdio transport requires a non-empty 'command'".to_string();
                    warnings.push(format!("server '{name}': {reason} — skipped"));
                    invalid.push(InvalidServer { name: name.clone(), reason });
                    continue;
                }
            }
            McpTransport::StreamableHttp => {
                let url = srv.url.as_deref().unwrap_or("").trim();
                if url.is_empty() {
                    let reason =
                        "streamable_http transport requires a non-empty 'url'".to_string();
                    warnings.push(format!("server '{name}': {reason} — skipped"));
                    invalid.push(InvalidServer { name: name.clone(), reason });
                    continue;
                }
            }
            McpTransport::UnixSocket => {
                let socket = srv.socket.as_deref().unwrap_or("").trim();
                if socket.is_empty() || socket == "@" {
                    let reason = "unix_socket transport requires a non-empty 'socket'".to_string();
                    warnings.push(format!("server '{name}': {reason} — skipped"));
                    invalid.push(InvalidServer { name: name.clone(), reason });
                    continue;
                }
            }
        }

        // A field the chosen transport cannot use is a mistake to report, not
        // a value to drop: `env` and `command` never reach an HTTP/socket
        // server, `headers` never reaches a child process, and `socket` only
        // applies to `unix_socket`.
        let misplaced = match transport {
            McpTransport::Stdio if !srv.headers.is_empty() => {
                Some("'headers' applies to streamable_http and unix_socket only; a child process gets 'env'")
            }
            McpTransport::Stdio if srv.socket.is_some() => {
                Some("'socket' applies to unix_socket only")
            }
            McpTransport::StreamableHttp if !srv.env.is_empty() => {
                Some("'env' applies to stdio only; an HTTP server gets 'headers'")
            }
            McpTransport::StreamableHttp if srv.socket.is_some() => {
                Some("'socket' applies to unix_socket only")
            }
            McpTransport::UnixSocket if !srv.env.is_empty() => {
                Some("'env' applies to stdio only; a unix_socket server gets 'headers'")
            }
            McpTransport::UnixSocket
                if srv.command.as_deref().is_some_and(|c| !c.trim().is_empty()) =>
            {
                Some("'command' applies to stdio only; unix_socket connects to an existing socket")
            }
            _ => None,
        };
        if let Some(reason) = misplaced {
            let reason = reason.to_string();
            warnings.push(format!("server '{name}': {reason} — skipped"));
            invalid.push(InvalidServer { name: name.clone(), reason });
            continue;
        }

        if let Some(Err(reason)) = srv.description.as_deref().map(check_description) {
            warnings.push(format!("server '{name}': {reason} — skipped"));
            invalid.push(InvalidServer { name: name.clone(), reason });
            continue;
        }

        // Before any value resolves: a missing secret keeps the server named.
        catalog.insert(name.clone(), srv.description.as_deref().map(|d| d.trim().to_string()));

        // `oauth` first: its transport and header-conflict checks are
        // structural, like the misplaced-field check above.
        let resolved = parse_oauth(&transport, srv).and_then(|oauth| {
            let env = resolve_values("env", &srv.env)?;
            Ok((env, resolve_values("headers", &srv.headers)?, oauth))
        });
        let (env, headers, oauth) = match resolved {
            Ok(triple) => triple,
            Err(reason) => {
                warnings.push(format!("server '{name}': {reason} — skipped"));
                invalid.push(InvalidServer { name: name.clone(), reason });
                continue;
            }
        };

        let url = match transport {
            McpTransport::UnixSocket => Some(
                srv.url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .unwrap_or(DEFAULT_UNIX_SOCKET_URL)
                    .to_string(),
            ),
            _ => srv.url.clone(),
        };

        servers.push(McpServerConfig {
            name: name.clone(),
            command: srv.command.clone().unwrap_or_default(),
            args: srv.args.clone(),
            env,
            cwd: srv.cwd.clone(),
            transport,
            url,
            socket: srv.socket.as_deref().map(|s| s.trim().to_string()),
            headers,
            call_timeout: srv.call_timeout_ms.map(std::time::Duration::from_millis),
            oauth,
        });
    }

    Ok(McpConfigLoad { servers, warnings, invalid, catalog })
}

/// Keys a `[servers.X.oauth]` table may hold.
const OAUTH_KEYS: &[&str] = &[
    "client_id",
    "client_secret",
    "client_metadata_url",
    "scopes",
    "redirect_uri",
    "extra_auth_params",
];

/// Interpret one server's `oauth` value: `true` (discover and register on
/// login), `false` (off), or a table of overrides. A shape or transport
/// mistake fails the entry; so does an unresolvable `client_id` or `client_secret` source.
///
/// Errors name the field, never a value, so they are safe to log and show.
fn parse_oauth(
    transport: &McpTransport,
    srv: &toml_types::ServerToml,
) -> Result<Option<McpOAuthConfig>, String> {
    let table = match &srv.oauth {
        None | Some(toml::Value::Boolean(false)) => return Ok(None),
        Some(toml::Value::Boolean(true)) => None,
        Some(toml::Value::Table(table)) => Some(table),
        Some(_) => {
            return Err("oauth must be true, false, or a [servers.<name>.oauth] table".to_string());
        }
    };

    if *transport != McpTransport::StreamableHttp {
        return Err(
            "'oauth' applies to streamable_http only; a stdio or unix_socket server has no \
             browser sign-in to run"
                .to_string(),
        );
    }
    if srv.headers.keys().any(|h| h.eq_ignore_ascii_case("authorization")) {
        return Err(
            "'oauth' and a static 'headers.authorization' both set the Authorization header; \
             keep one"
                .to_string(),
        );
    }

    let mut config = McpOAuthConfig::default();
    let Some(table) = table else {
        return Ok(Some(config));
    };

    let mut keys: Vec<&String> = table.keys().collect();
    keys.sort();
    if let Some(unknown) = keys.iter().find(|k| !OAUTH_KEYS.contains(&k.as_str())) {
        return Err(format!(
            "oauth.{unknown}: unknown key (expected one of {})",
            OAUTH_KEYS.join(", ")
        ));
    }

    let string = |key: &str| -> Result<Option<String>, String> {
        match table.get(key) {
            None => Ok(None),
            Some(toml::Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            Some(toml::Value::String(_)) => Err(format!("oauth.{key} is empty")),
            Some(_) => Err(format!("oauth.{key} must be a string")),
        }
    };

    if let Some(value) = table.get("client_id") {
        let id = match value {
            toml::Value::String(s) if s.trim().is_empty() => return Err("oauth.client_id is empty".to_string()),
            other => resolve_value("oauth", "client_id", other)?,
        };
        let id = id.trim().to_string();
        if id.is_empty() {
            return Err("oauth.client_id is empty".to_string());
        }
        config.client_id = Some(id);
    }
    config.client_metadata_url = string("client_metadata_url")?;
    config.redirect_uri = string("redirect_uri")?;

    if let Some(url) = &config.client_metadata_url {
        let usable = url::Url::parse(url)
            .is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some() && u.path() != "/");
        if !usable {
            return Err(
                "oauth.client_metadata_url must be an https URL with a path, e.g. \
                 https://example.com/client.json"
                    .to_string(),
            );
        }
    }
    if let Some(uri) = &config.redirect_uri
        && !url::Url::parse(uri).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
    {
        return Err("oauth.redirect_uri must be an http(s) URL".to_string());
    }

    if let Some(value) = table.get("client_secret") {
        let secret = match value {
            toml::Value::String(s) if s.is_empty() => return Err("oauth.client_secret is empty".to_string()),
            other => resolve_value("oauth", "client_secret", other)?,
        };
        config.client_secret = Some(secret);
    }
    if config.client_secret.is_some() && config.client_id.is_none() {
        return Err("oauth.client_secret needs oauth.client_id: the secret belongs to a pre-registered client".to_string());
    }

    match table.get("scopes") {
        None => {}
        Some(toml::Value::Array(items)) => {
            for item in items {
                match item {
                    toml::Value::String(s) if !s.is_empty() && !s.contains(char::is_whitespace) => {
                        config.scopes.push(s.clone());
                    }
                    _ => return Err("oauth.scopes must be an array of non-empty strings without spaces".to_string()),
                }
            }
        }
        Some(_) => return Err("oauth.scopes must be an array of strings".to_string()),
    }

    match table.get("extra_auth_params") {
        None => {}
        Some(toml::Value::Table(params)) => {
            let mut names: Vec<&String> = params.keys().collect();
            names.sort();
            for name in names {
                if RESERVED_AUTH_PARAMS.contains(&name.as_str()) {
                    return Err(format!(
                        "oauth.extra_auth_params.{name} is set by the sign-in itself and cannot be overridden"
                    ));
                }
                match &params[name] {
                    toml::Value::String(v) => {
                        config.extra_auth_params.insert(name.clone(), v.clone());
                    }
                    _ => return Err(format!("oauth.extra_auth_params.{name} must be a string")),
                }
            }
        }
        Some(_) => return Err("oauth.extra_auth_params must be a table of strings".to_string()),
    }

    Ok(Some(config))
}

/// Resolve every value in one `env` or `headers` table, or name the first
/// failure.
///
/// Deterministic: keys are visited in sorted order, so the same malformed file
/// always reports the same key.
fn resolve_values(
    field: &str,
    raw: &HashMap<String, toml::Value>,
) -> Result<HashMap<String, String>, String> {
    let mut names: Vec<&String> = raw.keys().collect();
    names.sort();

    let mut resolved = HashMap::with_capacity(names.len());
    for key in names {
        resolved.insert(key.clone(), resolve_value(field, key, &raw[key])?);
    }
    Ok(resolved)
}

/// Interpret one value: a literal string, or a table naming exactly one
/// source.
///
/// ```toml
/// env.RUST_LOG      = "debug"                      # literal
/// env.KAIBO_API_KEY = { file = "~/.kaibo-key" }    # trimmed file contents
/// env.GITHUB_TOKEN  = { env = "GITHUB_TOKEN" }     # the kernel's own environment
/// ```
///
/// Errors name the key and the source, never the resolved value, so they are
/// safe to log and to show a player.
fn resolve_value(field: &str, key: &str, value: &toml::Value) -> Result<String, String> {
    let table = match value {
        toml::Value::String(literal) => return Ok(literal.clone()),
        toml::Value::Table(table) => table,
        _ => {
            return Err(format!(
                "{field}.{key} must be a string, or a table naming one source: \
                 {{ file = \"…\" }} or {{ env = \"…\" }}"
            ));
        }
    };

    if table.is_empty() {
        return Err(format!(
            "{field}.{key} is an empty table — name one source: \
             {{ file = \"…\" }} or {{ env = \"…\" }}"
        ));
    }
    if table.len() > 1 {
        let mut named: Vec<&str> = table.keys().map(String::as_str).collect();
        named.sort();
        return Err(format!(
            "{field}.{key} names {} sources ({}) — a source table takes exactly one",
            table.len(),
            named.join(", ")
        ));
    }

    let (source, argument) = table.iter().next().expect("table holds exactly one key");
    let argument = argument
        .as_str()
        .ok_or_else(|| format!("{field}.{key}: '{source}' must be a string"))?;

    match source.as_str() {
        "file" => read_secret_file(argument).map_err(|e| format!("{field}.{key}: {e}")),
        "env" => read_secret_env(argument).map_err(|e| format!("{field}.{key}: {e}")),
        "command" => Err(format!(
            "{field}.{key}: a command source is not implemented — use \
             {{ file = \"…\" }} or {{ env = \"…\" }}"
        )),
        other => Err(format!(
            "{field}.{key}: unknown source '{other}' — use file or env"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const DEFAULT_MCP_TOML: &str = include_str!("../../../../assets/defaults/mcp.toml");

    /// The shipped default must parse clean **and** launch nothing.
    ///
    /// A seeded server entry spawns a real, unsandboxed subprocess in every
    /// kernel booted from this default — including every kernel a test boots,
    /// where it opened the developer's live `~/.local/state` (2026-08-15). The
    /// emptiness is the point, so it is what this asserts.
    #[test]
    fn default_mcp_toml_parses_and_launches_nothing() {
        let load = load_mcp_config_toml(DEFAULT_MCP_TOML).unwrap();
        assert!(load.warnings.is_empty(), "warnings: {:?}", load.warnings);
        assert!(
            load.servers.is_empty(),
            "the shipped mcp.toml must configure no servers — a seeded entry \
             spawns a host process in every fresh kernel, tests included; got {:?}",
            load.servers.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
    }

    // ---- env value resolution -------------------------------------------

    #[test]
    fn a_literal_env_value_still_parses() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env = { RUST_LOG = "debug" }
            "#,
        )
        .unwrap();
        assert_eq!(load.servers[0].env["RUST_LOG"], "debug");
        assert!(load.invalid.is_empty());
    }

    #[test]
    fn a_file_source_is_read_and_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kaibo-key");
        std::fs::write(&path, "  sk-from-file\n").unwrap();

        let toml = format!(
            r#"
            [servers.kaibo]
            command = "kaibo-mcp"
            env.KAIBO_API_KEY = {{ file = "{}" }}
            "#,
            path.to_str().unwrap()
        );
        let load = load_mcp_config_toml(&toml).unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers[0].env["KAIBO_API_KEY"], "sk-from-file");
    }

    #[test]
    fn an_env_source_reads_the_kernels_own_environment() {
        // SAFETY: single-threaded test; unique var name avoids cross-test races.
        unsafe {
            std::env::set_var("KAIJUTSU_MCP_TOML_TEST_TOKEN", "sk-from-env");
        }
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = { env = "KAIJUTSU_MCP_TOML_TEST_TOKEN" }
            "#,
        )
        .unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers[0].env["TOKEN"], "sk-from-env");
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("KAIJUTSU_MCP_TOML_TEST_TOKEN");
        }
    }

    /// The whole reason resolution happens here: an unresolvable secret is a
    /// per-entry failure, so the server is FAILED and visible rather than
    /// launched with a blank credential — and its neighbors still start.
    #[test]
    fn an_unresolvable_secret_fails_its_entry_not_the_file() {
        let load = load_mcp_config_toml(
            r#"
            [servers.broken]
            command = "x"
            env.TOKEN = { file = "/nonexistent/path/to/token" }

            [servers.healthy]
            command = "y"
            "#,
        )
        .unwrap();

        assert_eq!(load.servers.len(), 1, "the healthy neighbor must still launch");
        assert_eq!(load.servers[0].name, "healthy");
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
        assert!(load.invalid[0].reason.contains("env.TOKEN"), "{}", load.invalid[0].reason);
        assert!(
            load.invalid[0].reason.contains("/nonexistent/path/to/token"),
            "the reason must name the source: {}",
            load.invalid[0].reason
        );
        assert_eq!(load.warnings.len(), 1);
    }

    #[test]
    fn an_empty_secret_file_is_not_an_empty_env_var() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blank");
        std::fs::write(&path, "   \n").unwrap();

        let toml = format!(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = {{ file = "{}" }}
            "#,
            path.to_str().unwrap()
        );
        let load = load_mcp_config_toml(&toml).unwrap();
        assert!(load.servers.is_empty(), "a blank credential must not launch a server");
        assert!(load.invalid[0].reason.contains("empty after trimming"));
    }

    #[test]
    fn an_unset_env_source_fails_the_entry() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = { env = "KAIJUTSU_MCP_TOML_TEST_DEFINITELY_UNSET" }
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty());
        assert!(load.invalid[0].reason.contains("is not set"), "{}", load.invalid[0].reason);
    }

    /// `command` is deferred, not unknown — host process execution has one
    /// owner, so the message says what to use instead of falling into the
    /// generic unknown-source path.
    #[test]
    fn a_command_source_is_deferred_with_an_instruction() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = { command = "pass show gh/token" }
            "#,
        )
        .unwrap();
        let reason = &load.invalid[0].reason;
        assert!(reason.contains("not implemented"), "{reason}");
        assert!(reason.contains("file"), "the message must name the alternatives: {reason}");
    }

    #[test]
    fn an_unknown_source_is_loud_not_ignored() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = { fil = "~/.token" }
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty(), "a typo'd source must not silently drop the value");
        assert!(load.invalid[0].reason.contains("unknown source 'fil'"), "{}", load.invalid[0].reason);
    }

    #[test]
    fn two_sources_in_one_value_fail_the_entry() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = { file = "~/.token", env = "TOKEN" }
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty());
        let reason = &load.invalid[0].reason;
        assert!(reason.contains("exactly one"), "{reason}");
        assert!(reason.contains("env, file"), "the reason must name both: {reason}");
    }

    #[test]
    fn a_non_string_env_value_fails_the_entry() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            env.PORT = 8080
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty());
        assert!(load.invalid[0].reason.contains("env.PORT"), "{}", load.invalid[0].reason);
    }

    /// A failure message is logged and shown to players, so it must never
    /// quote the value it just read.
    #[test]
    fn a_failure_reason_never_carries_the_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "sk-super-secret-value").unwrap();

        // Resolvable file, but paired with a second source — the failure
        // happens after the value is reachable.
        let toml = format!(
            r#"
            [servers.a]
            command = "x"
            env.TOKEN = {{ file = "{}", env = "TOKEN" }}
            "#,
            path.to_str().unwrap()
        );
        let load = load_mcp_config_toml(&toml).unwrap();
        assert!(
            !load.invalid[0].reason.contains("sk-super-secret-value"),
            "the reason leaked the secret: {}",
            load.invalid[0].reason
        );
    }

    // ---- headers ---------------------------------------------------------

    /// The exa shape: an HTTP server whose credential rides in a header and
    /// never appears in the config file.
    #[test]
    fn a_header_value_resolves_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exa-key");
        std::fs::write(&path, "exa-secret\n").unwrap();

        let toml = format!(
            r#"
            [servers.exa]
            transport = "streamable_http"
            url = "https://mcp.exa.ai/mcp"
            headers.x-api-key = {{ file = "{}" }}
            "#,
            path.to_str().unwrap()
        );
        let load = load_mcp_config_toml(&toml).unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers[0].headers["x-api-key"], "exa-secret");
        assert_eq!(load.servers[0].url.as_deref(), Some("https://mcp.exa.ai/mcp"));
    }

    #[test]
    fn a_header_failure_names_the_headers_field_not_env() {
        let load = load_mcp_config_toml(
            r#"
            [servers.exa]
            transport = "streamable_http"
            url = "https://mcp.exa.ai/mcp"
            headers.x-api-key = { file = "/nonexistent/exa-key" }
            "#,
        )
        .unwrap();
        let reason = &load.invalid[0].reason;
        assert!(reason.contains("headers.x-api-key"), "{reason}");
        assert!(!reason.contains("env."), "{reason}");
    }

    /// A field the transport cannot use is reported, never dropped: `headers`
    /// on a child process would simply never be sent.
    #[test]
    fn headers_on_a_stdio_server_fail_the_entry() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            headers.x-api-key = "literal"
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty());
        assert!(load.invalid[0].reason.contains("streamable_http and unix_socket only"), "{}", load.invalid[0].reason);
    }

    #[test]
    fn env_on_an_http_server_fails_the_entry() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://example.invalid/mcp"
            env.TOKEN = "literal"
            "#,
        )
        .unwrap();
        assert!(load.servers.is_empty());
        assert!(load.invalid[0].reason.contains("stdio only"), "{}", load.invalid[0].reason);
    }

    /// A resolution failure must not be reported before the cheaper structural
    /// check that would have rejected the entry anyway.
    #[test]
    fn a_misplaced_field_is_reported_before_its_value_is_resolved() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "x"
            headers.x-api-key = { file = "/nonexistent/key" }
            "#,
        )
        .unwrap();
        assert!(load.invalid[0].reason.contains("streamable_http and unix_socket only"), "{}", load.invalid[0].reason);
    }

    #[test]
    fn stdio_server_parses() {
        let toml = r##"
[servers.kaibo]
command = "/home/player/src/kaibo/target/debug/kaibo"
args = ["--root", "/home/player/src/kaijutsu"]
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers.len(), 1);
        let s = &load.servers[0];
        assert_eq!(s.name, "kaibo");
        assert_eq!(s.command, "/home/player/src/kaibo/target/debug/kaibo");
        assert_eq!(s.args, vec!["--root", "/home/player/src/kaijutsu"]);
        assert_eq!(s.transport, McpTransport::Stdio);
    }

    #[test]
    fn http_server_parses() {
        let toml = r##"
[servers.holler]
transport = "streamable_http"
url = "http://localhost:8080"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers.len(), 1);
        let s = &load.servers[0];
        assert_eq!(s.name, "holler");
        assert_eq!(s.transport, McpTransport::StreamableHttp);
        assert_eq!(s.url.as_deref(), Some("http://localhost:8080"));
    }

    #[test]
    fn disabled_server_is_excluded_without_a_warning() {
        let toml = r##"
[servers.active]
command = "/bin/active"

[servers.disabled]
command = "/bin/disabled"
enabled = false
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers.len(), 1);
        assert_eq!(load.servers[0].name, "active");
        assert!(
            load.warnings.is_empty(),
            "disabling a server is not a malformed entry"
        );
    }

    #[test]
    fn env_and_cwd_parse() {
        let toml = r##"
[servers.test]
command = "/bin/test"
cwd = "/work/dir"

[servers.test.env]
API_KEY = "secret"
DEBUG = "1"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        let s = &load.servers[0];
        assert_eq!(s.env.get("API_KEY").unwrap(), "secret");
        assert_eq!(s.env.get("DEBUG").unwrap(), "1");
        assert_eq!(s.cwd.as_deref(), Some("/work/dir"));
    }

    /// Component 3: the per-server QoS override that reaches `InstancePolicy`
    /// at registration.
    #[test]
    fn call_timeout_ms_parses_into_a_duration() {
        let toml = r##"
[servers.kaibo]
command = "/home/player/src/kaibo/target/debug/kaibo"
call_timeout_ms = 900000
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers[0].call_timeout, Some(Duration::from_millis(900_000)));
    }

    #[test]
    fn the_catalog_names_what_is_configured() {
        let toml = r#"
[servers.a]
command = "a"
description = " issues and sprints "
[servers.b]
command = "b"
[servers.c]
command = "c"
enabled = false
[servers.d]
command = "d"
env.KEY = { file = "/nonexistent/key" }
description = "kept without its secret"
[servers.e]
transport = "carrier pigeon"
[servers.f]
"#;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.catalog.into_iter().collect::<Vec<_>>(), vec![
            ("a".to_string(), Some("issues and sprints".to_string())),
            ("b".to_string(), None),
            ("d".to_string(), Some("kept without its secret".to_string())),
        ]);
    }

    #[test]
    fn an_unusable_server_name_fails_its_server() {
        for bad in ["", " a", "a ", "two\\nlines", "bell\\u0007"] {
            let toml = format!("[servers.\"{bad}\"]\ncommand = \"a\"\n[servers.ok]\ncommand = \"ok\"\n");
            let load = load_mcp_config_toml(&toml).unwrap();
            assert_eq!(load.servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["ok"], "{bad:?}");
            assert_eq!(load.catalog.keys().collect::<Vec<_>>(), ["ok"], "{bad:?}");
            assert_eq!(load.invalid.len(), 1, "{bad:?}");
            assert!(load.invalid[0].reason.contains("server name"), "{bad:?}: {}", load.invalid[0].reason);
        }
    }

    #[test]
    fn an_unusable_description_fails_its_server() {
        let long = "x".repeat(121);
        for bad in ["", "   ", "two\\nlines", "bell\\u0007", "sep\\u2028", long.as_str()] {
            let toml = format!("[servers.a]\ncommand = \"a\"\ndescription = \"{bad}\"\n[servers.ok]\ncommand = \"ok\"\n");
            let load = load_mcp_config_toml(&toml).unwrap();
            assert_eq!(load.servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["ok"], "{bad:?}");
            assert_eq!(load.invalid.len(), 1, "{bad:?}");
            assert!(load.invalid[0].reason.contains("'description'"), "{bad:?}: {}", load.invalid[0].reason);
            assert!(!load.catalog.contains_key("a"), "{bad:?}");
        }
        let at_limit = format!("[servers.a]\ncommand = \"a\"\ndescription = \"{}\"\n", "é".repeat(120));
        assert!(load_mcp_config_toml(&at_limit).unwrap().invalid.is_empty());
    }

    #[test]
    fn call_timeout_ms_absent_is_none() {
        let toml = r##"
[servers.plain]
command = "/bin/plain"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers[0].call_timeout, None);
    }

    #[test]
    fn empty_file_parses_to_no_servers() {
        let load = load_mcp_config_toml("").unwrap();
        assert!(load.servers.is_empty());
        assert!(load.warnings.is_empty());
    }

    #[test]
    fn whole_file_syntax_error_is_a_hard_err() {
        let result = load_mcp_config_toml("[invalid");
        assert!(result.is_err());
    }

    // ---- Per-entry malformed handling: loud, not fatal ----------------

    #[test]
    fn stdio_with_empty_command_is_a_warning_not_a_hard_error() {
        let toml = r##"
[servers.broken]
command = ""

[servers.fine]
command = "/bin/fine"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers.len(), 1, "the malformed entry is dropped");
        assert_eq!(load.servers[0].name, "fine", "the other entry still loads");
        assert_eq!(load.warnings.len(), 1);
        assert!(load.warnings[0].contains("broken"));
        assert!(load.warnings[0].contains("command"));
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
        assert!(load.invalid[0].reason.contains("command"));
    }

    #[test]
    fn stdio_with_no_command_at_all_is_a_warning() {
        let toml = r##"
[servers.broken]
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.servers.is_empty());
        assert_eq!(load.warnings.len(), 1);
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
    }

    #[test]
    fn streamable_http_with_no_url_is_a_warning() {
        let toml = r##"
[servers.broken]
transport = "streamable_http"

[servers.fine]
command = "/bin/fine"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert_eq!(load.servers.len(), 1);
        assert_eq!(load.servers[0].name, "fine");
        assert_eq!(load.warnings.len(), 1);
        assert!(load.warnings[0].contains("broken"));
        assert!(load.warnings[0].contains("url"));
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
        assert!(load.invalid[0].reason.contains("url"));
    }

    #[test]
    fn unrecognized_transport_is_a_warning_not_a_silent_stdio_fallback() {
        // The deleted mcp_config.rs silently defaulted an unrecognized
        // `transport` string to Stdio (`_ => McpTransport::Stdio`). Silent
        // fallbacks are a mistake (CLAUDE.md) — an operator who typos
        // "streemable_http" should see it, not get a stdio spawn of
        // whatever `command` happens to be set (or isn't).
        let toml = r##"
[servers.broken]
transport = "carrier_pigeon"
command = "/bin/whatever"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.servers.is_empty());
        assert_eq!(load.warnings.len(), 1);
        assert!(load.warnings[0].contains("carrier_pigeon"));

        // Defect: dropping the entry at parse time with only a free-text
        // warning meant it never reached `reconcile_external_mcp_servers`
        // and so was never recorded in `Broker::external_mcp_failures` — to
        // `kj mcp list`/`status` it simply didn't exist. `invalid` is the
        // structured (name, reason) counterpart callers use to surface a
        // malformed entry as an explicitly FAILED server instead.
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
        assert!(load.invalid[0].reason.contains("carrier_pigeon"));
    }

    #[test]
    fn one_malformed_entry_does_not_take_down_the_rest() {
        let toml = r##"
[servers.a]
command = "/bin/a"

[servers.broken]
transport = "nonsense"

[servers.b]
command = "/bin/b"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        let names: Vec<&str> = load.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(load.warnings.len(), 1);
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
    }

    #[test]
    fn server_order_is_deterministic() {
        let toml = r##"
[servers.zebra]
command = "/bin/z"
[servers.alpha]
command = "/bin/a"
[servers.mango]
command = "/bin/m"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        let names: Vec<&str> = load.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "mango", "zebra"]);
    }

    // ---- unix_socket transport ------------------------------------------

    #[test]
    fn unix_socket_server_parses_with_default_url() {
        let toml = r##"
[servers.local]
transport = "unix_socket"
socket = "/run/user/1000/kaijutsu-mcp.sock"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers.len(), 1);
        let s = &load.servers[0];
        assert_eq!(s.name, "local");
        assert_eq!(s.transport, McpTransport::UnixSocket);
        assert_eq!(s.socket.as_deref(), Some("/run/user/1000/kaijutsu-mcp.sock"));
        assert_eq!(s.url.as_deref(), Some("http://localhost/mcp"));
    }

    #[test]
    fn unix_socket_server_accepts_custom_url_and_headers() {
        let toml = r##"
[servers.local]
transport = "unix_socket"
socket = "/tmp/mcp.sock"
url = "http://mcp.local/custom"
headers.x-token = "abc"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers.len(), 1);
        let s = &load.servers[0];
        assert_eq!(s.transport, McpTransport::UnixSocket);
        assert_eq!(s.socket.as_deref(), Some("/tmp/mcp.sock"));
        assert_eq!(s.url.as_deref(), Some("http://mcp.local/custom"));
        assert_eq!(s.headers.get("x-token").map(String::as_str), Some("abc"));
    }

    #[test]
    fn unix_socket_without_socket_is_a_warning() {
        let toml = r##"
[servers.broken]
transport = "unix_socket"
"##;
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.servers.is_empty());
        assert_eq!(load.invalid.len(), 1);
        assert_eq!(load.invalid[0].name, "broken");
        assert!(load.invalid[0].reason.contains("socket"), "{}", load.invalid[0].reason);
    }

    #[test]
    fn unix_socket_rejects_env_and_command() {
        let with_env = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "unix_socket"
            socket = "/tmp/a.sock"
            env.FOO = "bar"
            "#,
        )
        .unwrap();
        assert!(with_env.servers.is_empty());
        assert!(with_env.invalid[0].reason.contains("stdio only"), "{}", with_env.invalid[0].reason);

        let with_cmd = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "unix_socket"
            socket = "/tmp/a.sock"
            command = "/bin/a"
            "#,
        )
        .unwrap();
        assert!(with_cmd.servers.is_empty());
        assert!(with_cmd.invalid[0].reason.contains("command"), "{}", with_cmd.invalid[0].reason);
    }

    #[test]
    fn socket_on_stdio_or_http_is_rejected() {
        let on_stdio = load_mcp_config_toml(
            r#"
            [servers.a]
            command = "/bin/a"
            socket = "/tmp/a.sock"
            "#,
        )
        .unwrap();
        assert!(on_stdio.servers.is_empty());
        assert!(on_stdio.invalid[0].reason.contains("unix_socket only"), "{}", on_stdio.invalid[0].reason);

        let on_http = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "http://localhost:8080/mcp"
            socket = "/tmp/a.sock"
            "#,
        )
        .unwrap();
        assert!(on_http.servers.is_empty());
        assert!(on_http.invalid[0].reason.contains("unix_socket only"), "{}", on_http.invalid[0].reason);
    }

    // ---- oauth -----------------------------------------------------------

    fn oauth_reason(toml: &str) -> String {
        let load = load_mcp_config_toml(toml).unwrap();
        assert!(load.servers.is_empty(), "the entry must be dropped: {:?}", load.servers);
        assert_eq!(load.invalid.len(), 1, "{:?}", load.invalid);
        assert_eq!(load.warnings.len(), 1);
        load.invalid[0].reason.clone()
    }

    #[test]
    fn oauth_is_off_unless_asked_for() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            "#,
        )
        .unwrap();
        assert!(load.servers[0].oauth.is_none());
    }

    #[test]
    fn oauth_true_means_discover_and_register() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = true
            "#,
        )
        .unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers[0].oauth, Some(McpOAuthConfig::default()));
    }

    #[test]
    fn oauth_false_is_off_on_any_transport() {
        let load = load_mcp_config_toml(
            r#"
            [servers.http]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = false
            headers.Authorization = "Bearer static"

            [servers.local]
            command = "x"
            oauth = false
            "#,
        )
        .unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers.len(), 2);
        assert!(load.servers.iter().all(|s| s.oauth.is_none()));
    }

    #[test]
    fn an_empty_oauth_table_is_oauth_true() {
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            [servers.a.oauth]
            "#,
        )
        .unwrap();
        assert_eq!(load.servers[0].oauth, Some(McpOAuthConfig::default()));
    }

    #[test]
    fn the_oauth_table_parses_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client-secret");
        std::fs::write(&path, "  secret-from-file\n").unwrap();
        let toml = format!(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"

            [servers.a.oauth]
            client_id = "app-1"
            client_secret = {{ file = "{}" }}
            client_metadata_url = "https://kaijutsu.example/client.json"
            scopes = ["read", "write"]
            redirect_uri = "http://127.0.0.1:9999/cb"
            extra_auth_params = {{ audience = "https://api.example", prompt = "consent" }}
            "#,
            path.to_str().unwrap()
        );
        let load = load_mcp_config_toml(&toml).unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        let oauth = load.servers[0].oauth.clone().unwrap();
        assert_eq!(oauth.client_id.as_deref(), Some("app-1"));
        assert_eq!(oauth.client_secret.as_deref(), Some("secret-from-file"));
        assert_eq!(oauth.client_metadata_url.as_deref(), Some("https://kaijutsu.example/client.json"));
        assert_eq!(oauth.scopes, vec!["read", "write"]);
        assert_eq!(oauth.redirect_uri.as_deref(), Some("http://127.0.0.1:9999/cb"));
        assert_eq!(oauth.extra_auth_params["audience"], "https://api.example");
        assert_eq!(oauth.extra_auth_params["prompt"], "consent");
    }

    #[test]
    fn the_client_secret_takes_a_literal_or_an_env_source() {
        // SAFETY: single-threaded test; unique var name avoids cross-test races.
        unsafe {
            std::env::set_var("KAIJUTSU_MCP_TOML_TEST_OAUTH_SECRET", "secret-from-env");
        }
        let load = load_mcp_config_toml(
            r#"
            [servers.env]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = { client_id = "a", client_secret = { env = "KAIJUTSU_MCP_TOML_TEST_OAUTH_SECRET" } }

            [servers.literal]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = { client_id = "a", client_secret = "secret-literal" }
            "#,
        )
        .unwrap();
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("KAIJUTSU_MCP_TOML_TEST_OAUTH_SECRET");
        }
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
        assert_eq!(load.servers[0].oauth.as_ref().unwrap().client_secret.as_deref(), Some("secret-from-env"));
        assert_eq!(load.servers[1].oauth.as_ref().unwrap().client_secret.as_deref(), Some("secret-literal"));
    }

    #[test]
    fn the_client_id_takes_a_file_or_env_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client-id");
        std::fs::write(&path, "  id-from-file\n").unwrap();
        let empty = dir.path().join("empty-id");
        std::fs::write(&empty, "  \n").unwrap();
        // SAFETY: single-threaded test; unique var name avoids cross-test races.
        unsafe {
            std::env::set_var("KAIJUTSU_MCP_TOML_TEST_OAUTH_ID", "id-from-env");
        }
        let load = load_mcp_config_toml(&format!(
            r#"
            [servers.file]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = {{ client_id = {{ file = "{}" }} }}

            [servers.env]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = {{ client_id = {{ env = "KAIJUTSU_MCP_TOML_TEST_OAUTH_ID" }}, client_secret = "s" }}

            [servers.blank]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = {{ client_id = {{ file = "{}" }} }}
            "#,
            path.to_str().unwrap(),
            empty.to_str().unwrap()
        ))
        .unwrap();
        // SAFETY: single-threaded test cleanup.
        unsafe {
            std::env::remove_var("KAIJUTSU_MCP_TOML_TEST_OAUTH_ID");
        }
        let id_of = |name: &str| {
            load.servers.iter().find(|s| s.name == name).and_then(|s| s.oauth.as_ref()?.client_id.clone())
        };
        assert_eq!(id_of("file").as_deref(), Some("id-from-file"));
        assert_eq!(id_of("env").as_deref(), Some("id-from-env"));
        assert_eq!(load.invalid.len(), 1, "{:?}", load.invalid);
        assert!(load.invalid[0].reason.contains("oauth.client_id"), "{}", load.invalid[0].reason);
    }

    #[test]
    fn oauth_on_stdio_or_unix_socket_fails_the_entry() {
        for toml in [
            r#"
            [servers.a]
            command = "x"
            oauth = true
            "#,
            r#"
            [servers.a]
            transport = "unix_socket"
            socket = "/tmp/a.sock"
            oauth = { client_id = "a" }
            "#,
        ] {
            let reason = oauth_reason(toml);
            assert!(reason.contains("streamable_http only"), "{reason}");
        }
    }

    #[test]
    fn oauth_beside_a_static_authorization_header_fails_the_entry() {
        for name in ["authorization", "Authorization", "AUTHORIZATION"] {
            let reason = oauth_reason(&format!(
                r#"
                [servers.a]
                transport = "streamable_http"
                url = "https://mcp.example/mcp"
                oauth = true
                headers.{name} = "Bearer static"
                "#
            ));
            assert!(reason.contains("headers.authorization"), "{reason}");
        }
        // Other headers coexist with oauth.
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = true
            headers.x-team = "kaijutsu"
            "#,
        )
        .unwrap();
        assert!(load.invalid.is_empty(), "{:?}", load.invalid);
    }

    #[test]
    fn a_client_secret_without_a_client_id_fails_the_entry() {
        let reason = oauth_reason(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = { client_secret = "s3cr3t-value" }
            "#,
        );
        assert!(reason.contains("oauth.client_secret needs oauth.client_id"), "{reason}");
    }

    #[test]
    fn unknown_keys_and_bad_types_inside_oauth_fail_cleanly() {
        let head = r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
        "#;
        let cases = [
            ("oauth = { clientid = \"a\" }", "oauth.clientid: unknown key"),
            ("oauth = { client_id = 7 }", "oauth.client_id must be a string"),
            ("oauth = { client_id = \"\" }", "oauth.client_id is empty"),
            ("oauth = { scopes = \"read\" }", "oauth.scopes must be an array"),
            ("oauth = { scopes = [\"a b\"] }", "oauth.scopes must be an array of non-empty strings"),
            ("oauth = { scopes = [1] }", "oauth.scopes must be an array of non-empty strings"),
            ("oauth = { extra_auth_params = \"x\" }", "oauth.extra_auth_params must be a table"),
            ("oauth = { extra_auth_params = { a = 1 } }", "oauth.extra_auth_params.a must be a string"),
            ("oauth = { extra_auth_params = { state = \"x\" } }", "cannot be overridden"),
            ("oauth = { extra_auth_params = { redirect_uri = \"x\" } }", "cannot be overridden"),
            ("oauth = { client_metadata_url = \"http://x.example/c.json\" }", "must be an https URL"),
            ("oauth = { client_metadata_url = \"https://x.example/\" }", "must be an https URL"),
            ("oauth = { redirect_uri = \"not a url\" }", "must be an http(s) URL"),
            ("oauth = { client_id = \"a\", client_secret = 5 }", "oauth.client_secret must be a string"),
            ("oauth = { client_id = \"a\", client_secret = { fil = \"x\" } }", "unknown source 'fil'"),
            ("oauth = \"yes\"", "oauth must be true, false"),
            ("oauth = 1", "oauth must be true, false"),
        ];
        for (line, expect) in cases {
            let reason = oauth_reason(&format!("{head}\n{line}\n"));
            assert!(reason.contains(expect), "{line}: {reason}");
        }
    }

    #[test]
    fn an_unresolvable_client_secret_fails_its_entry_and_spares_its_neighbors() {
        let load = load_mcp_config_toml(
            r#"
            [servers.broken]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = { client_id = "a", client_secret = { file = "/nonexistent/oauth-secret" } }

            [servers.fine]
            command = "y"
            "#,
        )
        .unwrap();
        assert_eq!(load.servers.len(), 1);
        assert_eq!(load.servers[0].name, "fine");
        assert!(load.invalid[0].reason.contains("oauth.client_secret"), "{}", load.invalid[0].reason);
        assert!(load.invalid[0].reason.contains("/nonexistent/oauth-secret"), "names the source");
    }

    /// A reason is logged and shown to players: whatever the entry's
    /// `client_secret` held, no failure may quote it.
    #[test]
    fn no_oauth_failure_carries_the_client_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client-secret");
        std::fs::write(&path, "file-secret-value-9f3a").unwrap();
        let file_secret = format!("{{ file = \"{}\" }}", path.to_str().unwrap());

        let failing_tails = [
            // Secret without an id.
            String::new(),
            // Secret beside an id, but a later key is wrong.
            "client_id = \"a\"\nscopes = \"read\"".to_string(),
            "client_id = \"a\"\nbogus = true".to_string(),
            "client_id = \"a\"\nextra_auth_params = { state = \"x\" }".to_string(),
            "client_id = \"a\"\nredirect_uri = \"not a url\"".to_string(),
        ];
        for secret in ["\"literal-secret-value-7c1d\"".to_string(), file_secret] {
            for tail in &failing_tails {
                let toml = format!(
                    "[servers.a]\ntransport = \"streamable_http\"\nurl = \"https://mcp.example/mcp\"\n\
                     [servers.a.oauth]\nclient_secret = {secret}\n{tail}\n"
                );
                let load = load_mcp_config_toml(&toml).unwrap();
                assert!(load.servers.is_empty(), "{toml}");
                for text in load.invalid.iter().map(|i| i.reason.as_str()).chain(load.warnings.iter().map(String::as_str)) {
                    for leaked in ["literal-secret-value-7c1d", "file-secret-value-9f3a"] {
                        assert!(!text.contains(leaked), "the failure leaked the secret: {text}");
                    }
                }
            }
        }

        // A resolved secret never shows in the config's Debug either.
        let load = load_mcp_config_toml(
            r#"
            [servers.a]
            transport = "streamable_http"
            url = "https://mcp.example/mcp"
            oauth = { client_id = "a", client_secret = "debug-secret-value-2b8e" }
            "#,
        )
        .unwrap();
        assert!(!format!("{:?}", load.servers[0]).contains("debug-secret-value-2b8e"));
    }
}
