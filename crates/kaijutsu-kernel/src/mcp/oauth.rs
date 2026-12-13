//! Native OAuth sign-in for MCP servers.
//!
//! [`McpOAuthRegistry`] runs the player-facing steps: `begin_login` discovers
//! the server's authorization server, picks a client and returns the URL to
//! open; the player pastes back the redirect, and `finish_login` exchanges the
//! code and stores the grant. `build_auth_manager` later rebuilds an rmcp
//! [`AuthorizationManager`] from the stored grant for a connection.
//!
//! Grants live in [`oauth_store`](super::oauth_store). A login's exchange runs
//! against an in-memory credential store and the whole envelope is written
//! once afterwards, so a failed exchange never clobbers a grant that works.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use oauth2::TokenResponse as _;
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, CredentialStore as _, InMemoryCredentialStore,
    OAuthClientConfig,
};
use url::Url;

use super::oauth_store::{FileCredentialStore, GRANT_VERSION, ServerGate, StoredMcpGrant, check_server_name};
use crate::llm::http_user_agent;

/// Where the browser is sent back to. Nothing listens there: the player pastes
/// the address the browser ends up at.
pub const DEFAULT_MCP_REDIRECT_URI: &str = "http://127.0.0.1:1456/mcp/callback";

/// How long a login waits for its pasted callback.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long the unauthenticated probe for a sign-in challenge may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Authorization-request parameters the login sets itself.
pub const RESERVED_AUTH_PARAMS: &[&str] = &[
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "code_challenge",
    "code_challenge_method",
    "resource",
];

/// One server's `oauth` settings from mcp.toml.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct McpOAuthConfig {
    /// A client id issued out of band; skips registration.
    pub client_id: Option<String>,
    /// The secret paired with `client_id`.
    pub client_secret: Option<String>,
    /// An https URL of a client metadata document, used when the server supports one.
    pub client_metadata_url: Option<String>,
    /// Scopes to ask for; empty lets the server's challenge decide.
    pub scopes: Vec<String>,
    pub redirect_uri: Option<String>,
    /// Extra authorization-request parameters, e.g. `access_type=offline`.
    pub extra_auth_params: BTreeMap<String, String>,
}

impl std::fmt::Debug for McpOAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "[REDACTED]"))
            .field("client_metadata_url", &self.client_metadata_url)
            .field("scopes", &self.scopes)
            .field("redirect_uri", &self.redirect_uri)
            .field("extra_auth_params", &self.extra_auth_params)
            .finish()
    }
}

/// Where one server's sign-in stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpOAuthStatus {
    NotSignedIn,
    SignedIn { expires_in_secs: Option<u64>, has_refresh_token: bool, scopes: Vec<String> },
    Expired { has_refresh_token: bool },
    /// The stored grant belongs to another URL than the one configured.
    UrlMismatch { stored_url: String },
    Error(String),
}

fn human_duration(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

impl std::fmt::Display for McpOAuthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn => write!(f, "not signed in"),
            Self::SignedIn { expires_in_secs, has_refresh_token, scopes } => {
                let mut notes = Vec::new();
                match expires_in_secs {
                    Some(s) => notes.push(format!("token expires in {}", human_duration(*s))),
                    None => notes.push("token expiry unknown".to_string()),
                }
                notes.push(if *has_refresh_token { "refreshable" } else { "no refresh token" }.to_string());
                if !scopes.is_empty() {
                    notes.push(format!("scopes: {}", scopes.join(" ")));
                }
                write!(f, "signed in ({})", notes.join(", "))
            }
            Self::Expired { has_refresh_token: true } => {
                write!(f, "token expired (refreshes on the next connection)")
            }
            Self::Expired { has_refresh_token: false } => {
                write!(f, "token expired and cannot be refreshed; log in again")
            }
            Self::UrlMismatch { stored_url } => {
                write!(f, "signed in for a different URL ({stored_url}); log in again")
            }
            Self::Error(e) => write!(f, "error: {e}"),
        }
    }
}

/// What `begin_login` hands the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeginLoginResult {
    /// Open this in a browser.
    pub authorize_url: String,
    /// The address the browser will be sent back to; paste what it shows.
    pub redirect_uri: String,
}

/// Why a stored sign-in cannot be used to connect.
#[derive(Debug, thiserror::Error)]
pub enum McpOAuthConnectError {
    #[error("MCP server '{server}' is not signed in; log in to it first")]
    NotSignedIn { server: String },
    #[error(
        "MCP server '{server}' is configured for {configured_url}, but its stored sign-in is for \
         {stored_url}; log in again"
    )]
    UrlMismatch { server: String, stored_url: String, configured_url: String },
    #[error("{0}")]
    Other(String),
}

/// A login waiting for its pasted callback.
struct PendingMcpAuth {
    manager: AuthorizationManager,
    server_url: String,
    redirect_uri: String,
    /// The `state` the authorize URL carries; checked before the login is spent.
    state: String,
    dcr_client_secret: Option<String>,
    metadata: AuthorizationMetadata,
    resource: Option<String>,
    started: Instant,
}

/// The kernel's MCP sign-in engine. Cheap to share behind an `Arc`.
pub struct McpOAuthRegistry {
    dir: PathBuf,
    http: reqwest::Client,
    gates: parking_lot::Mutex<HashMap<String, Arc<ServerGate>>>,
    pending: parking_lot::Mutex<HashMap<String, PendingMcpAuth>>,
}

impl std::fmt::Debug for McpOAuthRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthRegistry").field("dir", &self.dir).finish_non_exhaustive()
    }
}

/// A parsed pasted callback.
#[derive(Debug, PartialEq, Eq)]
struct Callback {
    code: String,
    state: String,
    iss: Option<String>,
}

/// A pasted callback that cannot be used. `ends_login` is true when the
/// authorization server itself refused, so the waiting login is over.
#[derive(Debug, PartialEq, Eq)]
struct CallbackFault {
    message: String,
    ends_login: bool,
    /// The `state` an error callback carried, so it can be matched to a login.
    state: Option<String>,
}

/// Read a pasted redirect URL, or a bare query string, into its parts.
fn parse_callback(pasted: &str) -> Result<Callback, CallbackFault> {
    let fault = |message: String, ends_login: bool| CallbackFault { message, ends_login, state: None };
    let trimmed = pasted.trim().split('#').next().unwrap_or("");
    // A query string may itself carry a URL (`iss=https://…`), so only a leading
    // scheme says this is a whole address.
    let has_scheme = trimmed.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let query = if has_scheme {
        match Url::parse(trimmed) {
            Ok(url) => url.query().unwrap_or("").to_string(),
            Err(e) => return Err(fault(format!("the pasted callback is not a URL: {e}"), false)),
        }
    } else {
        trimmed.strip_prefix('?').unwrap_or(trimmed).to_string()
    };
    let params: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let get = |k: &str| params.get(k).map(String::as_str).filter(|v| !v.is_empty());

    if let Some(error) = get("error") {
        let detail = get("error_description").map(|d| format!(": {d}")).unwrap_or_default();
        let mut refused = fault(format!("the authorization server refused the login ({error}{detail})"), true);
        refused.state = get("state").map(str::to_string);
        return Err(refused);
    }
    let code = get("code").ok_or_else(|| {
        fault("the pasted callback has no 'code'; paste the whole address the browser ended up at".into(), false)
    })?;
    let state = get("state").ok_or_else(|| {
        fault("the pasted callback has no 'state'; paste the whole address the browser ended up at".into(), false)
    })?;
    Ok(Callback { code: code.to_string(), state: state.to_string(), iss: get("iss").map(str::to_string) })
}

fn parse_server_url(server_url: &str) -> Result<Url, String> {
    let url = Url::parse(server_url).map_err(|e| format!("MCP server URL {server_url:?} is not a URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("MCP server URL {server_url:?} must be an http(s) URL"));
    }
    Ok(url)
}

fn same_url(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn status_of(grant: &StoredMcpGrant, expected_url: &str) -> McpOAuthStatus {
    if !same_url(&grant.server_url, expected_url) {
        return McpOAuthStatus::UrlMismatch { stored_url: grant.server_url.clone() };
    }
    let Some(token) = &grant.credentials.token_response else {
        return McpOAuthStatus::NotSignedIn;
    };
    let has_refresh_token = token.refresh_token().is_some();
    let remaining = match (token.expires_in(), grant.credentials.token_received_at) {
        (Some(lifetime), Some(received)) => {
            Some(lifetime.as_secs().saturating_sub(now_secs().saturating_sub(received)))
        }
        _ => None,
    };
    match remaining {
        Some(0) => McpOAuthStatus::Expired { has_refresh_token },
        _ => McpOAuthStatus::SignedIn {
            expires_in_secs: remaining,
            has_refresh_token,
            scopes: grant.credentials.granted_scopes.clone(),
        },
    }
}

/// `offline_access` when the server advertises it, as rmcp does for scopes it selects itself.
fn with_offline_access(mut scopes: Vec<String>, metadata: &AuthorizationMetadata) -> Vec<String> {
    let supported = metadata.scopes_supported.as_ref().is_some_and(|s| s.iter().any(|s| s == "offline_access"));
    if !scopes.is_empty() && supported && !scopes.iter().any(|s| s == "offline_access") {
        scopes.push("offline_access".to_string());
    }
    scopes
}

impl McpOAuthRegistry {
    /// A registry keeping grants under `dir`. Nothing is created until the first write.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            http: reqwest::Client::builder()
                .user_agent(http_user_agent())
                .timeout(PROBE_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest::Client::builder must succeed on healthy host"),
            gates: Default::default(),
            pending: Default::default(),
        }
    }

    fn gate(&self, server_name: &str) -> Arc<ServerGate> {
        self.gates.lock().entry(server_name.to_string()).or_default().clone()
    }

    fn store(&self, server_name: &str) -> Result<FileCredentialStore, String> {
        FileCredentialStore::with_gate(&self.dir, server_name, self.gate(server_name))
    }

    /// Where `server_name`'s sign-in stands against the URL it is configured for.
    pub fn status(&self, server_name: &str, expected_url: &str) -> McpOAuthStatus {
        let store = match self.store(server_name) {
            Ok(s) => s,
            Err(e) => return McpOAuthStatus::Error(e),
        };
        match store.load_envelope() {
            Err(e) => McpOAuthStatus::Error(e),
            Ok(None) => McpOAuthStatus::NotSignedIn,
            Ok(Some(grant)) => status_of(&grant, expected_url),
        }
    }

    /// Ask the server for a sign-in challenge without credentials. Best effort:
    /// a server that answers anything but 401 (or not at all) just has none.
    async fn probe_challenge(&self, url: &Url) -> Option<String> {
        let accept = "application/json, text/event-stream";
        let initialize = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                       "clientInfo": {"name": "kaijutsu", "version": env!("CARGO_PKG_VERSION")}},
        });
        let mut response = self
            .http
            .post(url.clone())
            .header(reqwest::header::ACCEPT, accept)
            .json(&initialize)
            .send()
            .await
            .ok()?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            response = self.http.get(url.clone()).header(reqwest::header::ACCEPT, accept).send().await.ok()?;
        }
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return None;
        }
        let values: Vec<&str> = response
            .headers()
            .get_all(reqwest::header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        values.iter().find(|v| v.contains("resource_metadata")).or(values.first()).map(|v| v.to_string())
    }

    /// Start a login for `server_name`: discover, pick a client, and return the
    /// address to open. A new start replaces one still waiting.
    pub async fn begin_login(
        &self,
        server_name: &str,
        server_url: &str,
        config: &McpOAuthConfig,
    ) -> Result<BeginLoginResult, String> {
        let store = self.store(server_name)?;
        let parsed = parse_server_url(server_url)?;
        if let Some(reserved) = config.extra_auth_params.keys().find(|k| RESERVED_AUTH_PARAMS.contains(&k.as_str())) {
            return Err(format!("extra_auth_params.{reserved} is set by the login itself and cannot be overridden"));
        }
        let redirect_uri = config.redirect_uri.clone().unwrap_or_else(|| DEFAULT_MCP_REDIRECT_URI.to_string());
        Url::parse(&redirect_uri).map_err(|e| format!("redirect_uri {redirect_uri:?} is not a URL: {e}"))?;

        let challenge = self.probe_challenge(&parsed).await;
        let mut manager = AuthorizationManager::new(server_url)
            .await
            .map_err(|e| format!("cannot prepare OAuth for {server_url}: {e}"))?;
        let resolution = manager
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
            .map_err(|e| format!("OAuth discovery for {server_url} failed: {e}"))?;
        if !resolution.source.is_discovered() {
            tracing::warn!(server = server_name, "the MCP server published no OAuth metadata; using default endpoints");
        }
        let metadata = resolution.metadata;
        manager.set_metadata(metadata.clone());

        let scopes = if config.scopes.is_empty() {
            manager.select_initial_scopes(&[]).await
        } else {
            with_offline_access(config.scopes.clone(), &metadata)
        };
        let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();

        // A grant file we cannot read must not stop a fresh login that replaces it.
        let existing = store.load_envelope().unwrap_or_else(|e| {
            tracing::warn!(server = server_name, error = %e, "ignoring an unreadable stored MCP grant");
            None
        });
        let reusable = existing.as_ref().filter(|g| {
            same_url(&g.server_url, server_url)
                && g.redirect_uri.as_deref() == Some(redirect_uri.as_str())
                && g.credentials.issuer == metadata.issuer
        });
        let cimd_supported = metadata
            .additional_fields
            .get("client_id_metadata_document_supported")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // MCP client registration priority: pre-registered, a client this login
        // registered before (so a re-login makes no duplicate), a metadata
        // document, then dynamic registration.
        let (client, dcr_client_secret) = if let Some(id) = &config.client_id {
            let mut c = OAuthClientConfig::new(id.clone(), redirect_uri.clone()).with_scopes(scopes.clone());
            if let Some(secret) = &config.client_secret {
                c = c.with_client_secret(secret.clone());
            }
            (c, None)
        } else if let Some(g) = reusable {
            let mut c = OAuthClientConfig::new(g.credentials.client_id.clone(), redirect_uri.clone())
                .with_scopes(scopes.clone());
            if let Some(secret) = &g.dcr_client_secret {
                c = c.with_client_secret(secret.clone());
            }
            (c, g.dcr_client_secret.clone())
        } else if let (Some(doc), true) = (&config.client_metadata_url, cimd_supported) {
            (OAuthClientConfig::new(doc.clone(), redirect_uri.clone()).with_scopes(scopes.clone()), None)
        } else {
            // Called directly (not through AuthorizationSession) to keep any
            // client_secret the server issues.
            let c = manager
                .register_client("kaijutsu", &redirect_uri, &scope_refs)
                .await
                .map_err(|e| format!("client registration with {server_url} failed: {e}"))?;
            let secret = c.client_secret.clone();
            (c, secret)
        };
        manager.configure_client(client).map_err(|e| format!("cannot configure the OAuth client: {e}"))?;

        let raw = manager
            .get_authorization_url(&scope_refs)
            .await
            .map_err(|e| format!("cannot build the authorization URL: {e}"))?;
        let mut url = Url::parse(&raw).map_err(|e| format!("the authorization URL is malformed: {e}"))?;
        let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
        let state = param("state").ok_or("the authorization URL carries no state")?;
        let resource = param("resource");
        if !config.extra_auth_params.is_empty() {
            let mut query = url.query_pairs_mut();
            for (k, v) in &config.extra_auth_params {
                query.append_pair(k, v);
            }
        }
        let authorize_url = url.to_string();

        self.pending.lock().insert(
            server_name.to_string(),
            PendingMcpAuth {
                manager,
                server_url: server_url.to_string(),
                redirect_uri: redirect_uri.clone(),
                state,
                dcr_client_secret,
                metadata,
                resource,
                started: Instant::now(),
            },
        );
        Ok(BeginLoginResult { authorize_url, redirect_uri })
    }

    /// Finish `server_name`'s waiting login with the address the browser was
    /// sent back to (or just its query string), and store the grant.
    pub async fn finish_login(&self, server_name: &str, pasted_callback: &str) -> Result<McpOAuthStatus, String> {
        check_server_name(server_name)?;
        let none_waiting = || format!("no login is waiting for '{server_name}'; start one first");
        {
            let mut pending = self.pending.lock();
            match pending.get(server_name) {
                None => return Err(none_waiting()),
                Some(p) if p.started.elapsed() > LOGIN_TIMEOUT => {
                    pending.remove(server_name);
                    return Err(format!(
                        "the login for '{server_name}' started more than {} minutes ago; start it again",
                        LOGIN_TIMEOUT.as_secs() / 60
                    ));
                }
                Some(_) => {}
            }
        }
        let callback = match parse_callback(pasted_callback) {
            Ok(callback) => callback,
            Err(fault) => {
                if fault.ends_login {
                    let mut pending = self.pending.lock();
                    // A refusal that names another login's state is not this login's.
                    let foreign = fault
                        .state
                        .as_deref()
                        .is_some_and(|s| pending.get(server_name).is_some_and(|p| p.state != s));
                    if foreign {
                        return Err(format!(
                            "the pasted callback belongs to a different login than the one waiting for \
                             '{server_name}'; it was ignored ({})",
                            fault.message
                        ));
                    }
                    pending.remove(server_name);
                }
                return Err(fault.message);
            }
        };

        let store = self.store(server_name)?;
        let gate = self.gate(server_name);
        let _held = gate.lock.lock().await;

        // The code is single use: take the login before exchanging it.
        let pending = {
            let mut map = self.pending.lock();
            let Some(p) = map.get(server_name) else {
                return Err(none_waiting());
            };
            if p.state != callback.state {
                return Err(format!(
                    "the pasted callback belongs to a different login than the one waiting for \
                     '{server_name}'; paste the address from the most recent login URL"
                ));
            }
            map.remove(server_name).expect("the login was just seen")
        };
        let PendingMcpAuth { mut manager, server_url, redirect_uri, dcr_client_secret, metadata, resource, .. } =
            pending;

        let exchanged = InMemoryCredentialStore::new();
        manager.set_credential_store(exchanged.clone());
        manager
            .exchange_code_for_token_with_issuer(&callback.code, &callback.state, callback.iss.as_deref())
            .await
            .map_err(|e| format!("the token exchange for '{server_name}' failed: {e}; start the login again"))?;
        let credentials = exchanged
            .load()
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("the token exchange for '{server_name}' stored nothing"))?;

        store.save_envelope(&StoredMcpGrant {
            version: GRANT_VERSION,
            server_url: server_url.clone(),
            credentials,
            dcr_client_secret,
            redirect_uri: Some(redirect_uri),
            metadata: Some(metadata),
            resource,
        })?;
        Ok(self.status(server_name, &server_url))
    }

    /// Sign `server_name` out: its stored grant and any waiting login. A
    /// refresh or login under way finishes first. Returns whether it was signed in.
    pub async fn logout(&self, server_name: &str) -> Result<bool, String> {
        let store = self.store(server_name)?;
        let gate = self.gate(server_name);
        let _held = gate.lock.lock().await;
        self.pending.lock().remove(server_name);
        store.delete_envelope()
    }

    /// An rmcp manager for connecting to `server_url` with the stored grant. It
    /// refreshes tokens through the file store.
    ///
    /// The client is configured directly (not through rmcp's
    /// `initialize_from_store`, which would drop the client secret), with the
    /// secret from `config` or, failing that, the one registration issued.
    pub async fn build_auth_manager(
        &self,
        server_name: &str,
        server_url: &str,
        config: &McpOAuthConfig,
    ) -> Result<AuthorizationManager, McpOAuthConnectError> {
        let store = self.store(server_name).map_err(McpOAuthConnectError::Other)?;
        let grant = store
            .load_envelope()
            .map_err(McpOAuthConnectError::Other)?
            .ok_or_else(|| McpOAuthConnectError::NotSignedIn { server: server_name.to_string() })?;
        if !same_url(&grant.server_url, server_url) {
            return Err(McpOAuthConnectError::UrlMismatch {
                server: server_name.to_string(),
                stored_url: grant.server_url,
                configured_url: server_url.to_string(),
            });
        }
        if grant.credentials.token_response.is_none() {
            return Err(McpOAuthConnectError::NotSignedIn { server: server_name.to_string() });
        }
        if let Some(id) = &config.client_id
            && *id != grant.credentials.client_id
        {
            return Err(McpOAuthConnectError::Other(format!(
                "the configured client_id for '{server_name}' changed since it signed in; log in again"
            )));
        }

        let parsed = parse_server_url(server_url).map_err(McpOAuthConnectError::Other)?;
        let mut manager = AuthorizationManager::new(server_url)
            .await
            .map_err(|e| McpOAuthConnectError::Other(format!("cannot prepare OAuth for {server_url}: {e}")))?;
        manager.set_credential_store(store);

        // rmcp has no setter for the RFC 8707 resource: it only learns a
        // resource that differs from the server URL by discovering it again.
        let default_resource = parsed.to_string();
        let metadata = match grant.metadata.clone() {
            Some(cached) if grant.resource.as_deref().is_none_or(|r| r == default_resource) => cached,
            _ => {
                let fresh = manager.resolve_metadata().await.map_err(|e| {
                    McpOAuthConnectError::Other(format!("OAuth discovery for {server_url} failed: {e}"))
                })?;
                if !fresh.source.is_discovered() {
                    return Err(McpOAuthConnectError::Other(format!(
                        "{server_url} no longer publishes OAuth metadata; log in again"
                    )));
                }
                if let (Some(stored), Some(now)) = (&grant.credentials.issuer, &fresh.metadata.issuer)
                    && stored != now
                {
                    return Err(McpOAuthConnectError::Other(format!(
                        "the authorization server for '{server_name}' changed ({stored} -> {now}); log in again"
                    )));
                }
                fresh.metadata
            }
        };
        manager.set_metadata(metadata);

        let redirect_uri = grant
            .redirect_uri
            .clone()
            .or_else(|| config.redirect_uri.clone())
            .unwrap_or_else(|| DEFAULT_MCP_REDIRECT_URI.to_string());
        let mut client = OAuthClientConfig::new(grant.credentials.client_id.clone(), redirect_uri);
        if let Some(secret) = config.client_secret.clone().or(grant.dcr_client_secret.clone()) {
            client = client.with_client_secret(secret);
        }
        manager
            .configure_client(client)
            .map_err(|e| McpOAuthConnectError::Other(format!("cannot configure the OAuth client: {e}")))?;
        Ok(manager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use kaijutsu_council::test_server::{Captured, reply, serve_with};
    use rmcp::transport::auth::StoredCredentials;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Mutex, OnceLock};

    // ---- a scripted MCP server + authorization server on one origin ---------

    /// The pieces of a server's OAuth surface that differ between the shapes
    /// these tests cover.
    #[derive(Clone)]
    struct Shape {
        /// What `POST <mcp_path>` answers: 401, or 200 with no challenge at all.
        probe_status: u16,
        /// Whether a 401 carries a `WWW-Authenticate` challenge naming the PRM.
        challenge: bool,
        mcp_path: &'static str,
        /// PRM `resource` is the origin rather than the MCP URL.
        prm_origin_resource: bool,
        /// PRM lists the authorization server with a trailing slash.
        as_slash: bool,
        /// `None`: no registration endpoint. `Some(secret)`: DCR, issuing that secret.
        register: Option<Option<&'static str>>,
        auth_methods: Vec<&'static str>,
        /// Authorization-server metadata only at `/.well-known/openid-configuration`.
        openid_only: bool,
    }

    impl Shape {
        fn dcr() -> Self {
            Self {
                probe_status: 401,
                challenge: true,
                mcp_path: "/mcp",
                prm_origin_resource: false,
                as_slash: false,
                register: Some(Some("dcr-secret-1")),
                auth_methods: vec!["client_secret_basic"],
                openid_only: false,
            }
        }

        /// What calendarmcp.googleapis.com/mcp/v1 was seen to do.
        fn google_calendar() -> Self {
            Self {
                probe_status: 200,
                challenge: false,
                mcp_path: "/mcp/v1",
                prm_origin_resource: false,
                as_slash: true,
                register: None,
                auth_methods: vec!["client_secret_post", "client_secret_basic"],
                openid_only: true,
            }
        }
    }

    struct Mock {
        base: String,
        mcp_path: &'static str,
        seen: Arc<Mutex<Vec<Captured>>>,
    }

    impl Mock {
        fn url(&self) -> String {
            format!("{}{}", self.base, self.mcp_path)
        }

        fn count(&self, method: &str, path: &str) -> usize {
            self.seen.lock().unwrap().iter().filter(|r| r.method == method && r.path.split('?').next() == Some(path)).count()
        }

        /// Each POST to `path`: its form fields and `Authorization` header.
        fn forms(&self, path: &str) -> Vec<(HashMap<String, String>, Option<String>)> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST" && r.path == path)
                .map(|r| (form(&r.body), r.header("authorization").map(str::to_string)))
                .collect()
        }
    }

    fn form(body: &str) -> HashMap<String, String> {
        url::form_urlencoded::parse(body.as_bytes()).into_owned().collect()
    }

    fn query(url: &str) -> HashMap<String, String> {
        Url::parse(url).unwrap().query_pairs().into_owned().collect()
    }

    fn s256(verifier: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }

    fn basic(header: &Option<String>) -> String {
        let value = header.as_deref().expect("an Authorization header");
        let encoded = value.strip_prefix("Basic ").unwrap_or_else(|| panic!("not Basic auth: {value}"));
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded).unwrap()).unwrap()
    }

    fn token_json(access: &str, refresh: &str) -> String {
        serde_json::json!({
            "access_token": access, "token_type": "Bearer", "expires_in": 3600,
            "refresh_token": refresh, "scope": "read",
        })
        .to_string()
    }

    async fn mock(shape: Shape) -> Mock {
        let origin = Arc::new(OnceLock::<String>::new());
        let cell = origin.clone();
        let refreshes = Arc::new(Mutex::new(0u32));
        let prm_path = format!("/.well-known/oauth-protected-resource{}", shape.mcp_path);
        let mcp_path = shape.mcp_path;
        let (base, seen) = serve_with(move |req| {
            let base = cell.get().cloned().unwrap_or_default();
            let method = req.method.as_str();
            let path = req.path.split('?').next().unwrap_or("");
            let as_metadata = || {
                reply(
                    200,
                    serde_json::json!({
                        "issuer": base,
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": shape.register.map(|_| format!("{base}/register")),
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"],
                        "scopes_supported": ["read", "offline_access"],
                        "token_endpoint_auth_methods_supported": shape.auth_methods,
                    })
                    .to_string(),
                )
            };
            if method == "POST" && path == shape.mcp_path {
                if shape.probe_status == 401 {
                    let mut r = reply(401, "{}");
                    if shape.challenge {
                        r.headers.push(("www-authenticate", format!("Bearer resource_metadata=\"{base}{prm_path}\"")));
                    }
                    r
                } else {
                    reply(shape.probe_status, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
                }
            } else if method == "GET" && path == prm_path {
                let resource = if shape.prm_origin_resource { base.clone() } else { format!("{base}{}", shape.mcp_path) };
                let server = if shape.as_slash { format!("{base}/") } else { base.clone() };
                reply(
                    200,
                    serde_json::json!({
                        "resource": resource, "authorization_servers": [server], "scopes_supported": ["read"],
                    })
                    .to_string(),
                )
            } else if method == "GET"
                && (path == "/.well-known/openid-configuration"
                    || (path == "/.well-known/oauth-authorization-server" && !shape.openid_only))
            {
                as_metadata()
            } else if method == "POST" && path == "/register" {
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap_or_default();
                let mut out = serde_json::json!({"client_id": "dcr-client-1", "redirect_uris": body["redirect_uris"]});
                if let Some(Some(secret)) = shape.register {
                    out["client_secret"] = secret.into();
                }
                reply(201, out.to_string())
            } else if method == "POST" && path == "/token" {
                let f = form(&req.body);
                match f.get("grant_type").map(String::as_str) {
                    Some("authorization_code") if f.get("code").map(String::as_str) == Some("BAD") => {
                        reply(400, r#"{"error":"invalid_grant"}"#)
                    }
                    Some("authorization_code") => reply(200, token_json("at-1", "rt-1")),
                    Some("refresh_token") => {
                        let mut n = refreshes.lock().unwrap();
                        if f.get("refresh_token").map(String::as_str) == Some(format!("rt-{}", *n + 1).as_str()) {
                            *n += 1;
                            reply(200, token_json(&format!("at-{}", *n + 1), &format!("rt-{}", *n + 1)))
                        } else {
                            reply(400, r#"{"error":"invalid_grant"}"#)
                        }
                    }
                    _ => reply(400, r#"{"error":"unsupported_grant_type"}"#),
                }
            } else {
                reply(404, "{}")
            }
        })
        .await;
        origin.set(base.clone()).unwrap();
        Mock { base, mcp_path, seen }
    }

    fn registry(tmp: &tempfile::TempDir) -> McpOAuthRegistry {
        McpOAuthRegistry::at(tmp.path().join("mcp-oauth"))
    }

    /// Begin and finish a login the way a player would.
    async fn sign_in(
        reg: &McpOAuthRegistry,
        url: &str,
        config: &McpOAuthConfig,
    ) -> (HashMap<String, String>, McpOAuthStatus) {
        let begun = reg.begin_login("srv", url, config).await.unwrap();
        let q = query(&begun.authorize_url);
        let pasted = format!("{}?code=CODE&state={}", begun.redirect_uri, q["state"]);
        let status = reg.finish_login("srv", &pasted).await.unwrap();
        (q, status)
    }

    fn on_disk(tmp: &tempfile::TempDir) -> StoredMcpGrant {
        let path = tmp.path().join("mcp-oauth/srv.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn refresh_of(g: &StoredMcpGrant) -> Option<String> {
        g.credentials.token_response.as_ref()?.refresh_token().map(|r| r.secret().clone())
    }

    // ---- login flows ---------------------------------------------------------

    /// 401 probe with a challenge -> PRM -> AS metadata -> DCR issuing a
    /// client_secret -> PKCE authorize URL -> pasted code exchange -> a 0600
    /// grant; a restart's manager still sends the secret when it refreshes.
    #[tokio::test]
    async fn a_dcr_login_keeps_the_issued_client_secret_across_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let url = m.url();
        let config = McpOAuthConfig {
            extra_auth_params: [("audience".to_string(), "https://api.example".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(reg.status("srv", &url), McpOAuthStatus::NotSignedIn);

        let begun = reg.begin_login("srv", &url, &config).await.unwrap();
        assert_eq!(begun.redirect_uri, DEFAULT_MCP_REDIRECT_URI);
        let q = query(&begun.authorize_url);
        assert_eq!(Url::parse(&begun.authorize_url).unwrap().path(), "/authorize");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "dcr-client-1");
        assert_eq!(q["redirect_uri"], DEFAULT_MCP_REDIRECT_URI);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["resource"], url);
        assert_eq!(q["audience"], "https://api.example", "extra params ride the authorize URL");
        assert_eq!(q["scope"], "read offline_access");
        assert_eq!(m.count("POST", "/register"), 1);

        let status = reg.finish_login("srv", &format!("{}?code=CODE&state={}", begun.redirect_uri, q["state"])).await.unwrap();
        let McpOAuthStatus::SignedIn { expires_in_secs: Some(left), has_refresh_token: true, scopes } = status else {
            panic!("{status:?}");
        };
        assert!((3590..=3600).contains(&left), "{left}");
        assert_eq!(scopes, vec!["read"]);

        // The exchange proves the PKCE verifier and authenticates as the DCR client.
        let (exchange, auth) = m.forms("/token").remove(0);
        assert_eq!(exchange["grant_type"], "authorization_code");
        assert_eq!(s256(&exchange["code_verifier"]), q["code_challenge"]);
        assert_eq!(exchange["redirect_uri"], DEFAULT_MCP_REDIRECT_URI);
        assert_eq!(exchange["resource"], url);
        assert_eq!(basic(&auth), "dcr-client-1:dcr-secret-1");

        let path = tmp.path().join("mcp-oauth/srv.json");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let stored = on_disk(&tmp);
        assert_eq!(stored.server_url, url);
        assert_eq!(stored.dcr_client_secret.as_deref(), Some("dcr-secret-1"));
        assert_eq!(stored.redirect_uri.as_deref(), Some(DEFAULT_MCP_REDIRECT_URI));
        assert_eq!(stored.resource.as_deref(), Some(url.as_str()));
        assert!(stored.metadata.is_some());

        assert!(reg.finish_login("srv", &format!("code=CODE&state={}", q["state"])).await.unwrap_err().contains("no login is waiting"));

        // "Restart": a registry with no memory of the login rebuilds from the file.
        let restarted = registry(&tmp);
        let manager = restarted.build_auth_manager("srv", &url, &config).await.unwrap();
        manager.refresh_token().await.unwrap();
        let (refresh, auth) = m.forms("/token").remove(1);
        assert_eq!(refresh["grant_type"], "refresh_token");
        assert_eq!(refresh["refresh_token"], "rt-1");
        assert_eq!(refresh["resource"], url);
        assert_eq!(basic(&auth), "dcr-client-1:dcr-secret-1", "the secret survived the restart");
        assert_eq!(manager.get_access_token().await.unwrap(), "at-2");
        let rotated = on_disk(&tmp);
        assert_eq!(refresh_of(&rotated).as_deref(), Some("rt-2"));
        assert_eq!(rotated.dcr_client_secret.as_deref(), Some("dcr-secret-1"));
        assert_eq!(rotated.server_url, url);
        assert_eq!(mode(&path), 0o600);

        // A re-login reuses the registered client instead of registering another.
        let again = reg.begin_login("srv", &url, &config).await.unwrap();
        assert_eq!(query(&again.authorize_url)["client_id"], "dcr-client-1");
        assert_eq!(m.count("POST", "/register"), 1);
    }

    /// A pre-registered confidential client (secret in the request body, no
    /// challenge on the probe): no registration, the secret goes out on the
    /// exchange and on every refresh, and the rotated token is always the
    /// one sent next.
    #[tokio::test]
    async fn a_preregistered_confidential_client_sends_its_secret_and_rotates() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape {
            challenge: false,
            auth_methods: vec!["client_secret_post"],
            ..Shape::dcr()
        })
        .await;
        let reg = registry(&tmp);
        let url = m.url();
        let config = McpOAuthConfig {
            client_id: Some("pre-1".into()),
            client_secret: Some("pre-secret".into()),
            ..Default::default()
        };
        let (q, status) = sign_in(&reg, &url, &config).await;
        assert_eq!(q["client_id"], "pre-1");
        assert!(matches!(status, McpOAuthStatus::SignedIn { .. }), "{status:?}");
        assert_eq!(m.count("POST", "/register"), 0);
        assert!(on_disk(&tmp).dcr_client_secret.is_none(), "a configured secret is never written to disk");

        let (exchange, auth) = m.forms("/token").remove(0);
        assert_eq!((exchange["client_id"].as_str(), exchange["client_secret"].as_str()), ("pre-1", "pre-secret"));
        assert!(auth.is_none());

        let manager = reg.build_auth_manager("srv", &url, &config).await.unwrap();
        manager.refresh_token().await.unwrap();
        manager.refresh_token().await.unwrap();
        let forms = m.forms("/token");
        assert_eq!(forms.len(), 3);
        for (n, (f, _)) in forms.iter().skip(1).enumerate() {
            assert_eq!(f["refresh_token"], format!("rt-{}", n + 1));
            assert_eq!(f["client_secret"], "pre-secret");
            assert_eq!(f["client_id"], "pre-1");
        }
        assert_eq!(refresh_of(&on_disk(&tmp)).as_deref(), Some("rt-3"));

        // A changed client_id is another client's grant.
        let other = McpOAuthConfig { client_id: Some("pre-2".into()), ..config.clone() };
        let Err(err) = reg.build_auth_manager("srv", &url, &other).await else {
            panic!("another client's grant was offered");
        };
        assert!(matches!(&err, McpOAuthConnectError::Other(m) if m.contains("client_id")), "{err}");
    }

    /// The shape calendarmcp.googleapis.com/mcp/v1 was seen to have: the probe
    /// answers 200 (no challenge), the PRM is path-scoped and lists the
    /// authorization server with a trailing slash while its issuer has none,
    /// there is no registration endpoint, and OIDC discovery is the only
    /// metadata. A pre-registered confidential client signs in with
    /// access_type=offline and prompt=consent, and refreshes with its secret.
    #[tokio::test]
    async fn the_google_calendar_shape_signs_in_and_refreshes() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::google_calendar()).await;
        let reg = registry(&tmp);
        let url = m.url();
        assert!(url.ends_with("/mcp/v1"));
        let config = McpOAuthConfig {
            client_id: Some("gcal-client".into()),
            client_secret: Some("gcal-secret".into()),
            scopes: vec!["https://www.googleapis.com/auth/calendar.readonly".into()],
            extra_auth_params: [
                ("access_type".to_string(), "offline".to_string()),
                ("prompt".to_string(), "consent".to_string()),
            ]
            .into(),
            ..Default::default()
        };

        let (q, status) = sign_in(&reg, &url, &config).await;
        assert!(matches!(status, McpOAuthStatus::SignedIn { has_refresh_token: true, .. }), "{status:?}");
        assert_eq!(m.count("POST", "/mcp/v1"), 1, "the probe ran");
        assert_eq!(m.count("GET", "/.well-known/oauth-protected-resource/mcp/v1"), 1, "the PRM was found path-scoped");
        assert_eq!(m.count("GET", "/.well-known/openid-configuration"), 1, "OIDC discovery supplied the metadata");
        assert_eq!(m.count("POST", "/register"), 0);
        assert_eq!(q["client_id"], "gcal-client");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["prompt"], "consent");
        assert_eq!(q["resource"], url);
        assert_eq!(q["scope"], "https://www.googleapis.com/auth/calendar.readonly offline_access");

        let (exchange, auth) = m.forms("/token").remove(0);
        assert_eq!(s256(&exchange["code_verifier"]), q["code_challenge"]);
        assert_eq!(basic(&auth), "gcal-client:gcal-secret");

        let manager = reg.build_auth_manager("srv", &url, &config).await.unwrap();
        manager.refresh_token().await.unwrap();
        let (refresh, auth) = m.forms("/token").remove(1);
        assert_eq!(refresh["refresh_token"], "rt-1");
        assert_eq!(basic(&auth), "gcal-client:gcal-secret", "the secret rides the refresh");
        let stored = on_disk(&tmp);
        assert_eq!(refresh_of(&stored).as_deref(), Some("rt-2"));
        assert_eq!(stored.metadata.unwrap().issuer.as_deref(), Some(m.base.as_str()));
    }

    /// A PRM `resource` that is not the server URL is requested on the
    /// exchange and must be requested again on refresh, which rmcp only learns
    /// by discovering again.
    #[tokio::test]
    async fn a_resource_that_differs_from_the_url_survives_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape { prm_origin_resource: true, ..Shape::dcr() }).await;
        let reg = registry(&tmp);
        let url = m.url();
        let config = McpOAuthConfig::default();
        let (q, _) = sign_in(&reg, &url, &config).await;
        assert_eq!(q["resource"], m.base);
        assert_eq!(on_disk(&tmp).resource.as_deref(), Some(m.base.as_str()));

        let prm = "/.well-known/oauth-protected-resource/mcp";
        let before = m.count("GET", prm);
        let manager = registry(&tmp).build_auth_manager("srv", &url, &config).await.unwrap();
        assert_eq!(m.count("GET", prm), before + 1, "the resource is rediscovered");
        manager.refresh_token().await.unwrap();
        assert_eq!(m.forms("/token").remove(1).0["resource"], m.base);

        // A cached resource equal to the URL needs no network at all.
        let plain = tempfile::tempdir().unwrap();
        let m2 = mock(Shape::dcr()).await;
        let reg2 = registry(&plain);
        sign_in(&reg2, &m2.url(), &config).await;
        let seen = m2.seen.lock().unwrap().len();
        reg2.build_auth_manager("srv", &m2.url(), &config).await.unwrap();
        assert_eq!(m2.seen.lock().unwrap().len(), seen);
    }

    /// A failed exchange spends the login but leaves a working grant alone.
    #[tokio::test]
    async fn a_failed_exchange_keeps_the_existing_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let url = m.url();
        let config = McpOAuthConfig::default();
        sign_in(&reg, &url, &config).await;
        let before = std::fs::read(tmp.path().join("mcp-oauth/srv.json")).unwrap();

        let begun = reg.begin_login("srv", &url, &config).await.unwrap();
        let state = query(&begun.authorize_url)["state"].clone();
        let err = reg.finish_login("srv", &format!("code=BAD&state={state}")).await.unwrap_err();
        assert!(err.contains("token exchange") && err.contains("start the login again"), "{err}");
        assert_eq!(std::fs::read(tmp.path().join("mcp-oauth/srv.json")).unwrap(), before);
        assert!(matches!(reg.status("srv", &url), McpOAuthStatus::SignedIn { .. }));
        assert!(reg.finish_login("srv", &format!("code=CODE&state={state}")).await.unwrap_err().contains("no login is waiting"));
    }

    // ---- callbacks -----------------------------------------------------------

    #[test]
    fn a_callback_is_read_from_a_url_or_a_bare_query() {
        let want = Callback { code: "C 1".into(), state: "S".into(), iss: Some("https://as.example".into()) };
        for pasted in [
            "http://127.0.0.1:1456/mcp/callback?code=C%201&state=S&iss=https%3A%2F%2Fas.example",
            "  http://127.0.0.1:1456/mcp/callback?code=C+1&state=S&iss=https://as.example#frag  \n",
            "?code=C+1&state=S&iss=https://as.example",
            "code=C+1&state=S&iss=https://as.example#ignored",
        ] {
            assert_eq!(parse_callback(pasted).unwrap(), want, "{pasted}");
        }
        assert_eq!(parse_callback("code=a&state=b").unwrap().iss, None);
    }

    #[test]
    fn a_bad_callback_is_named_precisely() {
        let refused = parse_callback("http://x/cb?error=access_denied&error_description=user+said+no&state=s").unwrap_err();
        assert!(refused.ends_login);
        assert!(refused.message.contains("access_denied") && refused.message.contains("user said no"), "{refused:?}");
        // An error beats a code that rode along.
        assert!(parse_callback("error=server_error&code=c&state=s").unwrap_err().ends_login);

        for (pasted, missing) in [("state=s", "code"), ("code=c", "state"), ("code=&state=s", "code"), ("", "code")] {
            let fault = parse_callback(pasted).unwrap_err();
            assert!(!fault.ends_login, "a bad paste leaves the login waiting: {pasted}");
            assert!(fault.message.contains(&format!("no '{missing}'")), "{pasted}: {fault:?}");
        }
        assert!(parse_callback("http://[bad/cb?code=c&state=s").unwrap_err().message.contains("not a URL"));
    }

    #[tokio::test]
    async fn the_waiting_login_survives_a_bad_paste_but_not_a_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let url = m.url();
        assert!(reg.finish_login("srv", "code=c&state=s").await.unwrap_err().contains("no login is waiting"));

        let begun = reg.begin_login("srv", &url, &McpOAuthConfig::default()).await.unwrap();
        let state = query(&begun.authorize_url)["state"].clone();
        for (pasted, expect) in [
            (format!("state={state}"), "no 'code'"),
            ("code=c".to_string(), "no 'state'"),
            ("code=c&state=another".to_string(), "different login"),
        ] {
            let err = reg.finish_login("srv", &pasted).await.unwrap_err();
            assert!(err.contains(expect), "{err}");
            assert!(reg.pending.lock().contains_key("srv"), "still waiting after: {err}");
        }
        assert_eq!(m.forms("/token").len(), 0, "nothing reached the token endpoint");

        let err = reg.finish_login("srv", &format!("error=access_denied&error_description=nope&state={state}")).await.unwrap_err();
        assert!(err.contains("access_denied") && err.contains("nope"), "{err}");
        assert!(reg.finish_login("srv", &format!("code=c&state={state}")).await.unwrap_err().contains("no login is waiting"));
        assert_eq!(reg.status("srv", &url), McpOAuthStatus::NotSignedIn);
    }

    #[tokio::test]
    async fn a_refusal_from_another_login_leaves_the_waiting_one_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let begun = reg.begin_login("srv", &m.url(), &McpOAuthConfig::default()).await.unwrap();
        let state = query(&begun.authorize_url)["state"].clone();

        let err = reg.finish_login("srv", "error=access_denied&state=old-login").await.unwrap_err();
        assert!(err.contains("different login") && err.contains("access_denied"), "{err}");
        assert!(reg.pending.lock().contains_key("srv"), "an unrelated refusal must not cancel the login");

        // No state, or this login's state, still ends it.
        assert!(reg.finish_login("srv", "error=access_denied").await.unwrap_err().contains("access_denied"));
        assert!(!reg.pending.lock().contains_key("srv"));
        let begun = reg.begin_login("srv", &m.url(), &McpOAuthConfig::default()).await.unwrap();
        let state2 = query(&begun.authorize_url)["state"].clone();
        assert_ne!(state, state2);
        assert!(reg.finish_login("srv", &format!("error=access_denied&state={state2}")).await.is_err());
        assert!(!reg.pending.lock().contains_key("srv"));
    }

    #[tokio::test]
    async fn a_login_waits_only_so_long() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let begun = reg.begin_login("srv", &m.url(), &McpOAuthConfig::default()).await.unwrap();
        let state = query(&begun.authorize_url)["state"].clone();
        reg.pending.lock().get_mut("srv").unwrap().started = Instant::now() - LOGIN_TIMEOUT - Duration::from_secs(1);
        let err = reg.finish_login("srv", &format!("code=c&state={state}")).await.unwrap_err();
        assert!(err.contains("more than 15 minutes"), "{err}");
        assert!(!reg.pending.lock().contains_key("srv"));
        assert_eq!(m.forms("/token").len(), 0);
    }

    #[tokio::test]
    async fn begin_login_refuses_what_it_cannot_do_before_any_request() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = registry(&tmp);
        let ok = McpOAuthConfig::default();
        assert!(reg.begin_login("../x", "https://a/mcp", &ok).await.is_err());
        assert!(reg.begin_login("srv", "not a url", &ok).await.unwrap_err().contains("not a URL"));
        assert!(reg.begin_login("srv", "ftp://a/mcp", &ok).await.unwrap_err().contains("http(s)"));
        let reserved = McpOAuthConfig { extra_auth_params: [("state".to_string(), "x".to_string())].into(), ..Default::default() };
        assert!(reg.begin_login("srv", "https://a/mcp", &reserved).await.unwrap_err().contains("extra_auth_params.state"));
        let bad_redirect = McpOAuthConfig { redirect_uri: Some("nope".into()), ..Default::default() };
        assert!(reg.begin_login("srv", "https://a/mcp", &bad_redirect).await.unwrap_err().contains("redirect_uri"));
    }

    #[tokio::test]
    async fn logout_deletes_the_grant_and_the_waiting_login() {
        let tmp = tempfile::tempdir().unwrap();
        let m = mock(Shape::dcr()).await;
        let reg = registry(&tmp);
        let url = m.url();
        let config = McpOAuthConfig::default();
        assert!(!reg.logout("srv").await.unwrap(), "nothing to sign out of");
        sign_in(&reg, &url, &config).await;
        let begun = reg.begin_login("srv", &url, &config).await.unwrap();
        let state = query(&begun.authorize_url)["state"].clone();

        assert!(reg.logout("srv").await.unwrap());
        assert!(!tmp.path().join("mcp-oauth/srv.json").exists());
        assert_eq!(reg.status("srv", &url), McpOAuthStatus::NotSignedIn);
        assert!(reg.finish_login("srv", &format!("code=c&state={state}")).await.unwrap_err().contains("no login is waiting"));
        assert!(matches!(
            reg.build_auth_manager("srv", &url, &config).await,
            Err(McpOAuthConnectError::NotSignedIn { .. })
        ));
        assert!(!reg.logout("srv").await.unwrap());
        assert!(reg.logout("../x").await.is_err());
    }

    // ---- status and URL pinning (no network) ---------------------------------

    fn grant(url: &str, token: Option<(&str, Option<&str>)>, received_ago: u64) -> StoredMcpGrant {
        let token = token.map(|(access, refresh)| {
            let mut body = serde_json::json!({"access_token": access, "token_type": "Bearer", "expires_in": 3600});
            if let Some(r) = refresh {
                body["refresh_token"] = r.into();
            }
            serde_json::from_value(body).unwrap()
        });
        StoredMcpGrant {
            version: GRANT_VERSION,
            server_url: url.into(),
            credentials: StoredCredentials::new("client-1".into(), token, vec!["read".into()], Some(now_secs() - received_ago)),
            dcr_client_secret: Some("dcr".into()),
            redirect_uri: Some(DEFAULT_MCP_REDIRECT_URI.into()),
            metadata: Some(
                serde_json::from_value(serde_json::json!({
                    "authorization_endpoint": "https://as.example/authorize",
                    "token_endpoint": "https://as.example/token",
                    "issuer": "https://as.example",
                }))
                .unwrap(),
            ),
            resource: None,
        }
    }

    fn put(reg: &McpOAuthRegistry, g: &StoredMcpGrant) {
        reg.store("srv").unwrap().save_envelope(g).unwrap();
    }

    #[test]
    fn status_reports_where_the_sign_in_stands() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = registry(&tmp);
        let url = "https://mcp.example/mcp";
        assert_eq!(reg.status("srv", url), McpOAuthStatus::NotSignedIn);

        put(&reg, &grant(url, Some(("a", Some("r"))), 600));
        let McpOAuthStatus::SignedIn { expires_in_secs: Some(left), has_refresh_token: true, scopes } = reg.status("srv", url) else {
            panic!("{:?}", reg.status("srv", url));
        };
        assert!((2990..=3000).contains(&left), "{left}");
        assert_eq!(scopes, vec!["read"]);

        put(&reg, &grant(url, Some(("a", None)), 600));
        assert!(matches!(reg.status("srv", url), McpOAuthStatus::SignedIn { has_refresh_token: false, .. }));

        put(&reg, &grant(url, Some(("a", Some("r"))), 7200));
        assert_eq!(reg.status("srv", url), McpOAuthStatus::Expired { has_refresh_token: true });
        put(&reg, &grant(url, Some(("a", None)), 7200));
        assert_eq!(reg.status("srv", url), McpOAuthStatus::Expired { has_refresh_token: false });

        // A dead refresh token was cleared: the sign-in is gone, the client kept.
        put(&reg, &grant(url, None, 7200));
        assert_eq!(reg.status("srv", url), McpOAuthStatus::NotSignedIn);

        put(&reg, &grant("https://other.example/mcp", Some(("a", Some("r"))), 0));
        assert_eq!(reg.status("srv", url), McpOAuthStatus::UrlMismatch { stored_url: "https://other.example/mcp".into() });

        assert!(matches!(reg.status("../x", url), McpOAuthStatus::Error(_)));
        std::fs::write(tmp.path().join("mcp-oauth/srv.json"), "garbage").unwrap();
        assert!(matches!(reg.status("srv", url), McpOAuthStatus::Error(e) if e.contains("not an MCP grant")));
    }

    #[test]
    fn status_reads_aloud() {
        let signed = McpOAuthStatus::SignedIn { expires_in_secs: Some(3000), has_refresh_token: true, scopes: vec!["a".into(), "b".into()] };
        assert_eq!(signed.to_string(), "signed in (token expires in 50m, refreshable, scopes: a b)");
        assert_eq!(McpOAuthStatus::NotSignedIn.to_string(), "not signed in");
        assert!(McpOAuthStatus::Expired { has_refresh_token: false }.to_string().contains("log in again"));
        assert!(McpOAuthStatus::UrlMismatch { stored_url: "u".into() }.to_string().contains("(u)"));
        assert_eq!(McpOAuthStatus::Error("x".into()).to_string(), "error: x");
    }

    /// A grant is for one URL: configuring the server elsewhere refuses it.
    #[tokio::test]
    async fn a_grant_is_refused_for_another_url() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = registry(&tmp);
        let a = "https://a.example/mcp";
        let config = McpOAuthConfig::default();
        assert!(matches!(reg.build_auth_manager("srv", a, &config).await, Err(McpOAuthConnectError::NotSignedIn { .. })));

        put(&reg, &grant(a, Some(("a", Some("r"))), 0));
        assert!(reg.build_auth_manager("srv", a, &config).await.is_ok());
        let Err(McpOAuthConnectError::UrlMismatch { server, stored_url, configured_url }) =
            reg.build_auth_manager("srv", "https://b.example/mcp", &config).await
        else {
            panic!("a grant for A was offered to B");
        };
        assert_eq!((server.as_str(), stored_url.as_str(), configured_url.as_str()), ("srv", a, "https://b.example/mcp"));

        put(&reg, &grant(a, None, 0));
        assert!(matches!(reg.build_auth_manager("srv", a, &config).await, Err(McpOAuthConnectError::NotSignedIn { .. })));
    }

    #[test]
    fn secrets_stay_out_of_debug_output() {
        let config = McpOAuthConfig { client_id: Some("id".into()), client_secret: Some("hunter2-secret".into()), ..Default::default() };
        let shown = format!("{config:?} {:?}", registry(&tempfile::tempdir().unwrap()));
        assert!(!shown.contains("hunter2-secret"), "{shown}");
        assert!(shown.contains("id"));
    }
}

