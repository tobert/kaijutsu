//! `kj mcp` — visibility and reconciliation for external MCP servers
//! (mcp.toml: kaibo, bevy_brp, …). `list` also shows the servers connected
//! clients declared for one context each (`mcp::context_servers`).
//!
//! Before this verb existed, `kj config set mcp.toml` was a silent no-op at
//! runtime — nothing ever read the file back. `list` (alias `status`) makes
//! the configured-vs-actually-running split visible; `reload` re-reads
//! mcp.toml and reconciles the broker's live registrations against it (see
//! `mcp::external_registry`'s module doc for the reload semantics — in
//! short: adds new entries, removes entries no longer configured, and
//! refreshes `InstancePolicy` on entries that stay running, but never
//! reconnects an already-running server even if its `command`/`args`
//! changed underneath it).
//!
//! ```text
//! kj mcp list               # alias: status
//! kj mcp reload            # re-read mcp.toml, reconcile
//! kj mcp restart <name>    # stop one server, then reconcile so it comes back
//! kj mcp login <name>      # sign in to an `oauth` server (paste-back, see below)
//! kj mcp logout <name>     # forget the sign-in and stop the server
//! ```

use clap::{Parser, Subcommand};

use crate::mcp::{Capability, Health, external_instance_id};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult, clap_help_for};

#[derive(Parser, Debug)]
#[command(
    name = "mcp",
    about = "External MCP servers (mcp.toml) — configured-vs-running visibility + reload",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct McpArgs {
    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Subcommand, Debug)]
enum McpCommand {
    /// Show every configured server (mcp.toml) alongside what's actually
    /// registered on the broker, with health, then the servers connected
    /// clients declared for one context each.
    #[command(alias = "status")]
    List {},
    /// Re-read mcp.toml and reconcile: add newly-configured servers, remove
    /// ones no longer configured, refresh QoS policy on servers that stay
    /// running. Never reconnects an already-running server.
    Reload {},
    /// Stop one running server, then reconcile, so it comes back from its
    /// current mcp.toml entry. The way to apply a `command`/`args`/`env`
    /// edit, which `reload` never does to a running server.
    Restart {
        /// The `[servers.<name>]` key in mcp.toml
        name: String,
    },
    /// Sign in to a streamable_http server configured with `oauth`.
    ///
    /// Without --callback, prints an address to open in any browser. After
    /// you approve, the browser goes to the redirect address (by default
    /// http://127.0.0.1:1456/mcp/callback), which fails to load; that is
    /// expected. Copy that whole address and run this again with --callback
    /// '<address>' within 15 minutes; the waiting sign-in is held in memory,
    /// so a kernel restart between the two calls needs a fresh start. Once
    /// the sign-in is saved the server is (re)started with it.
    Login {
        /// The `[servers.<name>]` key in mcp.toml
        name: String,
        /// The address the browser ended on after you approved
        #[arg(long)]
        callback: Option<String>,
    },
    /// Forget a server's sign-in and stop it if it is running. The mcp.toml
    /// entry stays.
    Logout {
        /// The `[servers.<name>]` key in mcp.toml
        name: String,
    },
}

impl KjDispatcher {
    pub(crate) async fn dispatch_mcp(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return clap_help_for::<McpArgs>();
        }
        let parsed = match super::try_parse_cached::<McpArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), kaijutsu_types::ContentType::Plain);
                }
                return KjResult::Err(format!("kj mcp: {e}"));
            }
        };

        // `reload` re-reads mcp.toml and materializes it as running
        // processes — spawning and killing them, not just reading text — so
        // it carries more authority than the file write that produced the
        // new content. Gated on `ConfigWrite`, the same capability the
        // SQL-native model-config verbs use, rather than a bespoke one.
        // `list` is a read.
        // `login` and `logout` write the server's stored grant and start or
        // stop it, so they take the same gate as `kj backend login`.
        let gated = match parsed.command {
            McpCommand::List {} => None,
            McpCommand::Reload {} | McpCommand::Restart { .. } => Some("mcp reload"),
            McpCommand::Login { .. } => Some("mcp login"),
            McpCommand::Logout { .. } => Some("mcp logout"),
        };
        if let Some(verb) = gated
            && let Err(denied) = self.require_cap(caller, Capability::ConfigWrite, verb)
        {
            return denied;
        }

        match parsed.command {
            McpCommand::List {} => self.mcp_list().await,
            McpCommand::Reload {} => self.mcp_reload().await,
            McpCommand::Restart { name } => self.mcp_restart(&name).await,
            McpCommand::Login { name, callback } => self.mcp_login(&name, callback.as_deref()).await,
            McpCommand::Logout { name } => self.mcp_logout(&name).await,
        }
    }

    async fn mcp_list(&self) -> KjResult {
        use crate::mcp::load_mcp_config_toml;
        use crate::vfs::VfsOps;
        use kaijutsu_types::paths;

        let mcp_path = paths::config_path("mcp.toml");
        let raw = match self
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(&mcp_path))
            .await
        {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                return KjResult::Err(format!("kj mcp list: read {mcp_path}: {e}"));
            }
        };
        let load = match load_mcp_config_toml(&raw) {
            Ok(l) => l,
            Err(e) => {
                return KjResult::Err(format!(
                    "kj mcp list: {mcp_path} is unparseable: {e} — repair with \
                     `kj config reset mcp.toml`"
                ));
            }
        };

        let broker = self.kernel().broker();
        let registered: std::collections::HashSet<String> = broker
            .list_instances()
            .await
            .into_iter()
            .filter_map(|id| id.as_str().strip_prefix("external.").map(str::to_string))
            .collect();
        let last_failures: std::collections::HashMap<String, String> = broker
            .external_mcp_failures()
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
        // A structurally-invalid `[servers.X]` entry (bad transport, missing
        // `command`/`url`) never lands in `load.servers` — `load_mcp_config_toml`
        // drops it before it's a `McpServerConfig` at all. Without this,
        // such an entry had NO row here: not in `load.servers` (never
        // parsed clean), not in `registered` (never even attempted). `list`
        // reads mcp.toml directly rather than reconciling, so this must not
        // depend on `kj mcp reload` having run first — the fresh parse
        // result is the source of truth, `last_failures` is a fallback for
        // names this pass doesn't know about.
        let invalid: std::collections::HashMap<String, String> = load
            .invalid
            .iter()
            .map(|i| (i.name.clone(), i.reason.clone()))
            .collect();

        // Union of configured names, malformed-but-named entries, and
        // anything still registered under `external.*` (e.g. a stale
        // registration mid-reload race) — every name here is worth
        // showing, not just the ones that agree.
        let mut names: Vec<String> = load.servers.iter().map(|s| s.name.clone()).collect();
        for name in invalid.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        for r in &registered {
            if !names.contains(r) {
                names.push(r.clone());
            }
        }
        names.sort();

        let mut rows = Vec::with_capacity(names.len());
        for name in &names {
            let cfg = load.servers.iter().find(|s| &s.name == name);
            let is_running = registered.contains(name);
            let invalid_reason = invalid.get(name);
            let health = if is_running {
                match broker.instances_snapshot().await.get(&external_instance_id(name)) {
                    Some(server) => Some(server.health().await),
                    None => None,
                }
            } else {
                None
            };
            let status = if invalid_reason.is_some() {
                // Structurally malformed — never got a connect attempt, so
                // it's never "running"/"orphaned"; surfaced exactly like a
                // well-formed-but-unreachable entry rather than vanishing.
                "failed"
            } else {
                match (cfg.is_some(), is_running) {
                    (true, true) => "running",
                    (true, false) => "failed", // configured, enabled, not registered
                    (false, true) => "orphaned", // registered but no longer configured (reload pending)
                    (false, false) => "unknown", // unreachable in practice — in `names` because of one of the two sets
                }
            };
            let oauth = cfg
                .and_then(|c| c.oauth.as_ref().zip(c.url.as_deref()))
                .map(|(_, url)| self.kernel().mcp_oauth().status(name, url).to_string());
            rows.push((
                name.clone(),
                status,
                cfg.map(|c| format!("{:?}", c.transport)),
                health,
                invalid_reason.cloned().or_else(|| last_failures.get(name).cloned()),
                oauth,
            ));
        }

        let declared = self.kernel().context_mcp().list_all().await;
        if rows.is_empty() && declared.is_empty() {
            return KjResult::ok_with_data(
                "(no external MCP servers configured)".to_string(),
                serde_json::Value::Array(Vec::new()),
            );
        }

        let data = serde_json::Value::Array(
            rows.iter()
                .map(|(name, ..)| external_instance_id(name).as_str().to_string())
                .chain(declared.iter().map(|(_, _, instance)| instance.as_str().to_string()))
                .map(serde_json::Value::String)
                .collect(),
        );

        let mut lines = Vec::with_capacity(rows.len() + declared.len() + 1);
        for (name, status, transport, health, last_failure, oauth) in &rows {
            let health_str = match health {
                Some(Health::Ready) => " ready".to_string(),
                Some(Health::Degraded { reason }) => format!(" degraded ({reason})"),
                Some(Health::Down { reason }) => format!(" down ({reason})"),
                None => String::new(),
            };
            let transport_str = transport.as_deref().map(|t| format!(" [{t}]")).unwrap_or_default();
            let oauth_str = oauth.as_deref().map(|o| format!(" [oauth: {o}]")).unwrap_or_default();
            let mut line = format!("  {name} — {status}{transport_str}{health_str}{oauth_str}");
            if let Some(reason) = last_failure {
                line.push_str(&format!("\n    last failure: {reason}"));
            }
            lines.push(line);
        }
        if !declared.is_empty() {
            lines.push("declared by a connected client, one context each:".to_string());
            let snapshot = broker.instances_snapshot().await;
            for (context, name, instance) in &declared {
                let health = match snapshot.get(instance) {
                    Some(server) => match server.health().await {
                        Health::Ready => "ready".to_string(),
                        Health::Degraded { reason } => format!("degraded ({reason})"),
                        Health::Down { reason } => format!("down ({reason})"),
                    },
                    None => "not registered".to_string(),
                };
                lines.push(format!("  {name} — context {} {health}", context.short()));
            }
        }
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    async fn mcp_reload(&self) -> KjResult {
        use crate::mcp::reconcile_external_mcp_servers;

        let report = reconcile_external_mcp_servers(self.kernel()).await;

        let data = serde_json::json!({
            "added": report.added,
            "removed": report.removed,
            "unchanged": report.unchanged,
            "failed": report.failed,
            "warnings": report.warnings,
        });

        let message = format!(
            "mcp reload: {} added, {} removed, {} unchanged, {} failed, {} malformed entr{}",
            report.added.len(),
            report.removed.len(),
            report.unchanged.len(),
            report.failed.len(),
            report.warnings.len(),
            if report.warnings.len() == 1 { "y" } else { "ies" },
        );

        if report.is_clean() {
            KjResult::ok_with_data(message, data)
        } else {
            // Reload itself did not fail — a subset of entries did, and that
            // subset is fully captured in `data`/`message`. This is still an
            // `Ok` (not `Err`) because a partial reload with some servers
            // added/removed successfully is a real, useful outcome, not a
            // command failure — the failures are the point of surfacing this
            // loudly, not evidence the command itself broke.
            KjResult::ok_with_data(message, data)
        }
    }

    /// `restart <name>`: unregister the running instance, then run the same
    /// reconcile `reload` runs, which re-adds every configured server that
    /// is not running. No new state: the current mcp.toml entry is the
    /// only source. If the stop succeeds and the start fails, the server is
    /// down and the error says so.
    async fn mcp_restart(&self, name: &str) -> KjResult {
        use crate::mcp::reconcile_external_mcp_servers;

        let broker = self.kernel().broker();
        let instance = external_instance_id(name);
        let was_running = broker.list_instances().await.contains(&instance);
        if was_running && let Err(e) = broker.unregister_for_restart(&instance).await {
            return KjResult::Err(format!("kj mcp restart: stop '{name}': {e}"));
        }

        let report = reconcile_external_mcp_servers(self.kernel()).await;
        let data = serde_json::json!({
            "name": name,
            "was_running": was_running,
            "added": report.added,
            "failed": report.failed,
        });
        if report.added.iter().any(|n| n == name) {
            let verb = if was_running { "restarted" } else { "started" };
            KjResult::ok_with_data(format!("mcp restart: '{name}' {verb}"), data)
        } else if let Some((_, reason)) = report.failed.iter().find(|(n, _)| n == name) {
            KjResult::Err(format!(
                "kj mcp restart: '{name}' is stopped and failed to start: {reason}"
            ))
        } else {
            KjResult::Err(format!(
                "kj mcp restart: no server named '{name}' in mcp.toml — see `kj mcp list`"
            ))
        }
    }
}

impl KjDispatcher {
    /// The configured `oauth` server `name`, with the URL its grant is for.
    async fn oauth_server(
        &self,
        verb: &str,
        name: &str,
    ) -> Result<(crate::mcp::servers::McpServerConfig, crate::mcp::McpOAuthConfig, String), String> {
        use crate::mcp::load_mcp_config_toml;
        use crate::vfs::VfsOps;
        use kaijutsu_types::paths;

        let mcp_path = paths::config_path("mcp.toml");
        let raw = self
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(&mcp_path))
            .await
            .map_err(|e| format!("kj mcp {verb}: read {mcp_path}: {e}"))?;
        let load = load_mcp_config_toml(&String::from_utf8_lossy(&raw)).map_err(|e| {
            format!("kj mcp {verb}: {mcp_path} is unparseable: {e} — repair with `kj config reset mcp.toml`")
        })?;
        if let Some(invalid) = load.invalid.iter().find(|i| i.name == name) {
            return Err(format!(
                "kj mcp {verb}: the mcp.toml entry for '{name}' is invalid: {}",
                invalid.reason
            ));
        }
        let cfg = load.servers.into_iter().find(|s| s.name == name).ok_or_else(|| {
            format!("kj mcp {verb}: no server named '{name}' in mcp.toml — see `kj mcp list`")
        })?;
        let oauth = cfg.oauth.clone().ok_or_else(|| {
            format!(
                "kj mcp {verb}: '{name}' is not configured for OAuth; add `oauth = true` (or a \
                 [servers.{name}.oauth] table) to its mcp.toml entry"
            )
        })?;
        let url = cfg
            .url
            .clone()
            .ok_or_else(|| format!("kj mcp {verb}: '{name}' has no url in mcp.toml"))?;
        Ok((cfg, oauth, url))
    }

    /// `login <name>`: start a sign-in, or with `--callback` finish it, then
    /// start the server with the grant. A server that will not connect keeps
    /// the sign-in, so the player never has to sign in twice for it.
    async fn mcp_login(&self, name: &str, callback: Option<&str>) -> KjResult {
        use crate::mcp::reconcile_external_mcp_servers;

        let (cfg, oauth_config, url) = match self.oauth_server("login", name).await {
            Ok(found) => found,
            Err(e) => return KjResult::Err(e),
        };
        let registry = self.kernel().mcp_oauth();
        let Some(callback) = callback else {
            return match registry.begin_login(&cfg.name, &url, &oauth_config).await {
                Ok(begun) => KjResult::ok(format!(
                    "Open this address in a browser and approve the sign-in:\n\n{}\n\n\
                     The browser then goes to {}?... and fails to load; that is expected. \
                     Copy that whole address and run, within 15 minutes:\n\n  \
                     kj mcp login '{name}' --callback '<address>'",
                    begun.authorize_url, begun.redirect_uri
                )),
                Err(e) => KjResult::Err(format!("kj mcp login: {e}")),
            };
        };
        let status = match registry.finish_login(&cfg.name, callback).await {
            Ok(status) => status,
            Err(e) => return KjResult::Err(format!("kj mcp login: {e}")),
        };

        // Start the server on the new grant; a running one holds the old token.
        let broker = self.kernel().broker();
        let instance = external_instance_id(name);
        let was_running = broker.list_instances().await.contains(&instance);
        if was_running && let Err(e) = broker.unregister_for_restart(&instance).await {
            return KjResult::ok(format!(
                "{name} is signed in ({status}), but the running server could not be stopped to use it: \
                 {e}; run kj mcp restart '{name}'"
            ));
        }
        let report = reconcile_external_mcp_servers(self.kernel()).await;
        let data = serde_json::json!({
            "name": name,
            "was_running": was_running,
            "added": report.added,
            "failed": report.failed,
        });
        let connected = report.added.iter().any(|n| n == name);
        let message = if connected {
            format!("{name} is signed in ({status}); the server is {}", if was_running { "restarted" } else { "running" })
        } else if let Some((_, reason)) = report.failed.iter().find(|(n, _)| n == name) {
            format!(
                "{name} is signed in ({status}) and the sign-in is saved, but the server failed to \
                 start: {reason}\nFix that, then run kj mcp restart '{name}' — no new login is needed."
            )
        } else {
            format!("{name} is signed in ({status}); the server is already running")
        };
        KjResult::ok_with_data(message, data)
    }

    /// `logout <name>`: delete the grant and stop the server, which would
    /// otherwise keep using the token it holds in memory.
    async fn mcp_logout(&self, name: &str) -> KjResult {
        let was_signed_in = match self.kernel().mcp_oauth().logout(name).await {
            Ok(was) => was,
            Err(e) => return KjResult::Err(format!("kj mcp logout: {e}")),
        };
        let broker = self.kernel().broker();
        let instance = external_instance_id(name);
        let stopped = if broker.list_instances().await.contains(&instance) {
            if let Err(e) = broker.unregister(&instance).await {
                return KjResult::Err(format!(
                    "kj mcp logout: {name} is signed out, but its running server could not be stopped: {e}"
                ));
            }
            true
        } else {
            false
        };
        KjResult::ok(match (was_signed_in, stopped) {
            (true, true) => format!("{name} is signed out and its server is stopped"),
            (true, false) => format!("{name} is signed out"),
            (false, true) => format!("{name} was not signed in; its server is stopped"),
            (false, false) => format!("{name} was not signed in"),
        })
    }
}

// Verb class: kj/effect.rs
impl Classify for McpArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for McpCommand {
    fn effect(&self) -> Effect {
        match self {
            McpCommand::List { .. } => Effect::Read,
            McpCommand::Reload {}
            | McpCommand::Restart { .. }
            | McpCommand::Login { .. }
            | McpCommand::Logout { .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers;
    use crate::mcp::servers::external::oauth_test_server::OAuthMcpServer;
    use crate::vfs::VfsOps;
    use kaijutsu_types::paths;

    /// A dispatcher whose `/config/kernel` is the real host-file backend
    /// (`test_dispatcher_rc` seeds every config file including
    /// mcp.toml), with mcp.toml then overwritten to the given body — enough
    /// to exercise `kj mcp list`/`reload` through the real VFS path without
    /// standing up a full `create_shared_kernel` (which also boots
    /// LLM/semantic-index/etc.).
    async fn test_dispatcher(mcp_toml: &str) -> KjDispatcher {
        let d = test_helpers::test_dispatcher_rc().await;
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new(&paths::config_path("mcp.toml")),
                mcp_toml.as_bytes(),
            )
            .await
            .unwrap();
        d
    }

    #[tokio::test]
    async fn list_shows_servers_a_client_declared_for_a_context() {
        let d = test_dispatcher("").await;
        let ctx = kaijutsu_types::ContextId::new();
        d.kernel()
            .context_mcp()
            .insert_for_test(ctx, "fixture", kaijutsu_types::SessionId::new())
            .await;
        let caller = test_helpers::test_caller();

        let result = d.dispatch_mcp(&[s("list")], &caller).await;
        let KjResult::Ok { message, .. } = result else {
            panic!("expected Ok, got {result:?}");
        };
        assert!(
            message.contains(&format!("fixture — context {}", ctx.short())),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn list_shows_configured_but_unstartable_server_as_failed() {
        let d = test_dispatcher(
            r#"
[servers.ghost]
command = "/definitely/does/not/exist/mcp-server"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        // Nothing registered yet — mirrors the boot state before reconcile
        // has run for this entry.
        let result = d.dispatch_mcp(&[s("list")], &caller).await;
        let KjResult::Ok { message, .. } = result else {
            panic!("expected Ok, got {result:?}");
        };
        assert!(message.contains("ghost — failed"), "got: {message}");
    }

    /// Defect 3: a structurally-invalid `[servers.X]` entry (bad transport,
    /// missing `command`/`url`) used to be dropped inside
    /// `load_mcp_config_toml` with only a free-text warning — it never
    /// landed in `load.servers`, so `list`'s `names` (built from
    /// `load.servers` union what's registered) never contained it either.
    /// To an operator running `kj mcp list`, a typo'd entry simply didn't
    /// exist: no row, no reason, nothing to grep for. This must be visible
    /// even when `kj mcp reload` has never run (list reads mcp.toml
    /// directly, it doesn't reconcile).
    #[tokio::test]
    async fn list_shows_malformed_entry_as_failed_not_missing() {
        let d = test_dispatcher(
            r#"
[servers.typo]
transport = "streemable_http"
url = "http://localhost:9"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        let result = d.dispatch_mcp(&[s("list")], &caller).await;
        let KjResult::Ok { message, .. } = result else {
            panic!("expected Ok, got {result:?}");
        };
        assert!(message.contains("typo — failed"), "got: {message}");
        assert!(
            message.contains("last failure:") && message.contains("streemable_http"),
            "expected the reason to name the bad transport, got: {message}"
        );
    }

    #[tokio::test]
    async fn reload_then_list_shows_running() {
        let d = test_dispatcher(
            r#"
[servers.brp]
command = "/bin/true"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        // `/bin/true` exits immediately without speaking MCP, so connect()
        // fails fast — this exercises the reload→list pipeline end to end
        // without needing a real MCP-speaking subprocess. The "connects
        // successfully" path is covered by the `mcp_stub_server` fixture
        // used in the server-crate boot integration test.
        let reload = d.dispatch_mcp(&[s("reload")], &caller).await;
        assert!(reload.is_ok(), "{reload:?}");

        let result = d.dispatch_mcp(&[s("list")], &caller).await;
        let KjResult::Ok { message, .. } = result else {
            panic!("expected Ok, got {result:?}");
        };
        assert!(message.contains("brp — failed"), "got: {message}");
        assert!(message.contains("last failure:"), "got: {message}");
    }

    /// `/bin/true` cannot be restarted into a running server, so the verb
    /// reports the stopped state and the reason instead of a success.
    #[tokio::test]
    async fn restart_reports_a_server_that_fails_to_come_back() {
        let d = test_dispatcher(
            r#"
[servers.brp]
command = "/bin/true"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        let result = d.dispatch_mcp(&[s("restart"), s("brp")], &caller).await;
        let KjResult::Err(msg) = result else {
            panic!("expected Err, got {result:?}");
        };
        assert!(msg.contains("'brp'"), "{msg}");
        assert!(msg.contains("failed to start"), "{msg}");
    }

    #[tokio::test]
    async fn restart_refuses_a_name_not_in_mcp_toml() {
        let d = test_dispatcher(
            r#"
[servers.brp]
command = "/bin/true"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        let result = d.dispatch_mcp(&[s("restart"), s("nope")], &caller).await;
        let KjResult::Err(msg) = result else {
            panic!("expected Err, got {result:?}");
        };
        assert!(msg.contains("no server named 'nope'"), "{msg}");
        assert!(msg.contains("kj mcp list"), "{msg}");
    }

    #[tokio::test]
    async fn reload_denied_without_config_write_capability() {
        let d = test_dispatcher("").await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        let result = d.dispatch_mcp(&[s("reload")], &caller).await;
        assert!(matches!(result, KjResult::Err(_)));
    }

    #[tokio::test]
    async fn restart_denied_without_config_write_capability() {
        let d = test_dispatcher("").await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        let result = d.dispatch_mcp(&[s("restart"), s("brp")], &caller).await;
        assert!(matches!(result, KjResult::Err(_)));
    }

    #[tokio::test]
    async fn list_is_ungated_for_a_non_privileged_caller() {
        let d = test_dispatcher(
            r#"
[servers.brp]
command = "/bin/true"
"#,
        )
        .await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        let result = d.dispatch_mcp(&[s("list")], &caller).await;
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn login_and_logout_are_denied_without_config_write_capability() {
        let d = test_dispatcher("").await;
        let caller = test_helpers::caller_with_context(kaijutsu_types::ContextId::new());

        for argv in [vec![s("login"), s("linear")], vec![s("login"), s("linear"), s("--callback"), s("x")], vec![s("logout"), s("linear")]] {
            let KjResult::Err(msg) = d.dispatch_mcp(&argv, &caller).await else {
                panic!("{argv:?} must be denied");
            };
            assert!(msg.contains("denied"), "{msg}");
            assert!(!msg.contains("no server named"), "the gate comes before any lookup: {msg}");
        }
    }

    #[tokio::test]
    async fn login_refuses_an_unknown_a_non_oauth_and_an_invalid_server() {
        let d = test_dispatcher(
            r#"
[servers.plain]
transport = "streamable_http"
url = "http://127.0.0.1:9/mcp"

[servers.local]
command = "/bin/true"

[servers.typo]
transport = "streemable_http"
url = "http://127.0.0.1:9/mcp"
"#,
        )
        .await;
        let caller = test_helpers::test_caller();

        let err = |argv: Vec<String>| {
            let (d, caller) = (&d, &caller);
            async move {
                let KjResult::Err(msg) = d.dispatch_mcp(&argv, caller).await else { panic!("{argv:?} must fail") };
                msg
            }
        };
        assert!(err(vec![s("login"), s("nope")]).await.contains("no server named 'nope'"));
        let msg = err(vec![s("login"), s("plain")]).await;
        assert!(msg.contains("'plain' is not configured for OAuth") && msg.contains("oauth = true"), "{msg}");
        assert!(err(vec![s("login"), s("local")]).await.contains("not configured for OAuth"));
        let msg = err(vec![s("login"), s("typo"), s("--callback"), s("code=c&state=s")]).await;
        assert!(msg.contains("invalid") && msg.contains("streemable_http"), "{msg}");
    }

    #[tokio::test]
    async fn login_finishes_without_a_waiting_login_by_saying_so() {
        let server = OAuthMcpServer::start().await;
        let d = oauth_dispatcher(&server).await;
        let caller = test_helpers::test_caller();

        let KjResult::Err(msg) =
            d.dispatch_mcp(&[s("login"), s("linear"), s("--callback"), s("code=c&state=s")], &caller).await
        else {
            panic!("no login is waiting");
        };
        assert!(msg.contains("no login is waiting for 'linear'"), "{msg}");
    }

    async fn oauth_dispatcher(server: &OAuthMcpServer) -> KjDispatcher {
        test_dispatcher(&format!(
            "[servers.linear]\ntransport = \"streamable_http\"\nurl = \"{}\"\noauth = true\n",
            server.url
        ))
        .await
    }

    async fn run(d: &KjDispatcher, argv: &[&str]) -> String {
        let argv: Vec<String> = argv.iter().map(|a| s(a)).collect();
        match d.dispatch_mcp(&argv, &test_helpers::test_caller()).await {
            KjResult::Ok { message, .. } => message,
            other => panic!("kj mcp {argv:?}: {other:?}"),
        }
    }

    /// begin -> paste the callback -> the server connects -> list shows it
    /// signed in; logout stops it and list shows it signed out.
    #[tokio::test]
    async fn login_then_callback_connects_the_server_and_logout_stops_it() {
        let server = OAuthMcpServer::start().await;
        let d = oauth_dispatcher(&server).await;
        let broker = d.kernel().broker();
        let instance = external_instance_id("linear");

        let listed = run(&d, &["list"]).await;
        assert!(
            listed.contains("linear — failed [StreamableHttp] [oauth: not signed in]"),
            "{listed}"
        );

        let begun = run(&d, &["login", "linear"]).await;
        let authorize = begun.lines().find(|l| l.starts_with("http")).expect("the authorize URL is printed");
        assert!(authorize.contains("/authorize?") && authorize.contains("code_challenge="), "{begun}");
        assert!(begun.contains("within 15 minutes") && begun.contains("kj mcp login 'linear' --callback '<address>'"), "{begun}");
        assert!(!broker.list_instances().await.contains(&instance), "begin starts nothing");
        let state = url::Url::parse(authorize)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap();

        let finished = run(
            &d,
            &["login", "linear", "--callback", &format!("http://127.0.0.1:1456/mcp/callback?code=CODE&state={state}")],
        )
        .await;
        assert!(finished.contains("linear is signed in (") && finished.contains("the server is running"), "{finished}");
        assert!(broker.list_instances().await.contains(&instance));

        let listed = run(&d, &["list"]).await;
        assert!(
            listed.contains("linear — running [StreamableHttp] ready [oauth: signed in ("),
            "{listed}"
        );
        assert!(!listed.contains("last failure"), "{listed}");

        // A second login while it runs replaces the running server on the new grant.
        let begun = run(&d, &["login", "linear"]).await;
        let state = url::Url::parse(begun.lines().find(|l| l.starts_with("http")).unwrap())
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let again = run(&d, &["login", "linear", "--callback", &format!("code=CODE&state={state}")]).await;
        assert!(again.contains("the server is restarted"), "{again}");
        assert!(broker.list_instances().await.contains(&instance));

        let out = run(&d, &["logout", "linear"]).await;
        assert_eq!(out, "linear is signed out and its server is stopped");
        assert!(!broker.list_instances().await.contains(&instance), "the running server is unregistered");
        let listed = run(&d, &["list"]).await;
        assert!(listed.contains("[oauth: not signed in]"), "{listed}");
        assert_eq!(run(&d, &["logout", "linear"]).await, "linear was not signed in");
    }

    /// A server that cannot connect after sign-in keeps the sign-in, and the
    /// message says so and says why.
    #[tokio::test]
    async fn login_keeps_the_sign_in_when_the_server_will_not_connect() {
        let server = OAuthMcpServer::start().await;
        let d = oauth_dispatcher(&server).await;

        let begun = run(&d, &["login", "linear"]).await;
        let state = url::Url::parse(begun.lines().find(|l| l.starts_with("http")).unwrap())
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        // The server turns every token away, so the connect after sign-in fails.
        *server.state.reject_all.lock() = true;
        let message = run(&d, &["login", "linear", "--callback", &format!("code=CODE&state={state}")]).await;
        assert!(
            message.contains("linear is signed in (") && message.contains("the sign-in is saved")
                && message.contains("failed to start") && message.contains("no new login is needed"),
            "{message}"
        );
        let listed = run(&d, &["list"]).await;
        assert!(listed.contains("[oauth: signed in ("), "{listed}");
    }

    fn s(x: &str) -> String {
        x.to_string()
    }
}
