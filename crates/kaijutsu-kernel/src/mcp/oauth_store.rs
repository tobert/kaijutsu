//! File-backed OAuth credentials for MCP servers.
//!
//! One grant per server lives in `<dir>/<server>.json` (`0700` dir, `0600`
//! files; a symlinked dir is refused). The file is a [`StoredMcpGrant`]: rmcp's
//! [`StoredCredentials`] plus what a restart needs to refresh them — the server
//! URL the grant belongs to, a DCR-issued client secret, the redirect URI, the
//! authorization-server metadata and the RFC 8707 resource.
//!
//! [`FileCredentialStore`] is the rmcp [`CredentialStore`] for one server. rmcp
//! rotates refresh tokens on use, so a refresh holds [`acquire_refresh_guard`]
//! across its token request and save; `load`/`save` never take that lock. A
//! rotated grant whose write fails is kept in memory and outranks the file, so
//! a spent refresh token is never read back.
//!
//! [`acquire_refresh_guard`]: CredentialStore::acquire_refresh_guard

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::transport::auth::{
    AuthError, AuthorizationMetadata, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use serde::{Deserialize, Serialize};

/// The envelope version this build reads and writes.
pub const GRANT_VERSION: u32 = 1;

/// Refuse a server name that cannot name a credentials file.
pub fn check_server_name(name: &str) -> Result<(), String> {
    let safe = !name.is_empty()
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if safe {
        Ok(())
    } else {
        Err(format!(
            "an MCP server's name must use letters, digits, '-', '_' or '.' (not leading), \
             because it names its credentials file; {name:?} does not"
        ))
    }
}

/// One server's persisted sign-in.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredMcpGrant {
    pub version: u32,
    /// The MCP server URL the grant was minted for; a grant is never offered to another URL.
    pub server_url: String,
    pub credentials: StoredCredentials,
    /// The secret a dynamic client registration issued with `credentials.client_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dcr_client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    /// The authorization-server metadata the grant was minted against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<AuthorizationMetadata>,
    /// The RFC 8707 resource indicator the grant was requested for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

impl std::fmt::Debug for StoredMcpGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredMcpGrant")
            .field("version", &self.version)
            .field("server_url", &self.server_url)
            .field("credentials", &self.credentials)
            .field("dcr_client_secret", &self.dcr_client_secret.as_ref().map(|_| "[REDACTED]"))
            .field("redirect_uri", &self.redirect_uri)
            .field("resource", &self.resource)
            .finish_non_exhaustive()
    }
}

/// State shared by every [`FileCredentialStore`] of one server: the lock that
/// serializes refresh, sign-in and sign-out, and the grant whose write failed.
#[derive(Default)]
pub struct ServerGate {
    pub(crate) lock: Arc<tokio::sync::Mutex<()>>,
    unsaved: parking_lot::Mutex<Option<StoredMcpGrant>>,
}

/// rmcp's [`CredentialStore`] for one MCP server, on disk. Cheap to clone.
#[derive(Clone)]
pub struct FileCredentialStore {
    dir: PathBuf,
    name: String,
    gate: Arc<ServerGate>,
}

impl std::fmt::Debug for FileCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileCredentialStore")
            .field("dir", &self.dir)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl FileCredentialStore {
    /// A store for `name` in `dir` with its own lock. Nothing is created until the first write.
    pub fn new(dir: impl Into<PathBuf>, name: &str) -> Result<Self, String> {
        Self::with_gate(dir, name, Arc::default())
    }

    /// A store that shares `gate` with the other stores of the same server.
    pub fn with_gate(dir: impl Into<PathBuf>, name: &str, gate: Arc<ServerGate>) -> Result<Self, String> {
        check_server_name(name)?;
        Ok(Self { dir: dir.into(), name: name.to_string(), gate })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.json", self.name))
    }

    /// Create the directory at 0700, or tighten an existing one.
    ///
    /// Mirrors `llm::chatgpt::credentials`; the two keep separate files and formats.
    fn secure_dir(&self) -> Result<(), String> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(format!("{} is a symlink; refusing to keep credentials there", self.dir.display()))
            }
            Ok(meta) if !meta.is_dir() => Err(format!("{} is not a directory", self.dir.display())),
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("cannot set {} to mode 0700: {e}", self.dir.display()))?;
                    tracing::warn!(dir = %self.dir.display(), was = format!("{mode:o}"), "MCP credentials directory tightened to 0700");
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.dir)
                .map_err(|e| format!("cannot create {}: {e}", self.dir.display())),
            Err(e) => Err(format!("cannot read {}: {e}", self.dir.display())),
        }
    }

    /// Write `bytes` to `path` at 0600: a new exclusively created temporary
    /// file, synced, renamed into place, then the directory synced. A failed
    /// write removes its temporary file.
    fn write_private(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        self.secure_dir()?;
        let tmp = self.dir.join(format!(".write-{}.tmp", uuid::Uuid::new_v4().simple()));
        let write = || -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)?;
            std::fs::File::open(&self.dir)?.sync_all()
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
    }

    /// The grant for this server: one whose write failed, else the file.
    pub fn load_envelope(&self) -> Result<Option<StoredMcpGrant>, String> {
        if let Some(grant) = self.gate.unsaved.lock().as_ref() {
            return Ok(Some(grant.clone()));
        }
        match std::fs::symlink_metadata(&self.dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => self.secure_dir()?,
        }
        let path = self.path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a symlink; refusing to read credentials through it", path.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let grant: StoredMcpGrant =
            serde_json::from_slice(&bytes).map_err(|e| format!("{} is not an MCP grant: {e}", path.display()))?;
        if grant.version != GRANT_VERSION {
            return Err(format!(
                "{} is grant version {}; this build reads version {GRANT_VERSION}",
                path.display(),
                grant.version
            ));
        }
        Ok(Some(grant))
    }

    /// Write `grant` to disk and drop any unsaved copy it replaces.
    pub fn save_envelope(&self, grant: &StoredMcpGrant) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(grant).expect("a grant serializes");
        self.write_private(&self.path(), &bytes)?;
        *self.gate.unsaved.lock() = None;
        Ok(())
    }

    /// Delete the grant, on disk and in memory. Returns whether there was one.
    /// The caller holds the server's lock.
    pub fn delete_envelope(&self) -> Result<bool, String> {
        let held = self.gate.unsaved.lock().take().is_some();
        let path = self.path();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(held),
            Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
        }
    }

    /// Write `grant`; when that fails, keep it in memory so a rotated refresh
    /// token is not lost. The disk error is returned for the caller to log.
    fn persist_or_hold(&self, grant: StoredMcpGrant) -> Result<(), String> {
        let result = self.save_envelope(&grant);
        if let Err(e) = &result {
            tracing::error!(
                server = %self.name,
                error = %e,
                "an MCP OAuth grant could not be saved; it is kept in memory, and a restart will need a new login"
            );
            *self.gate.unsaved.lock() = Some(grant);
        }
        result
    }
}

fn store_error(message: String) -> AuthError {
    AuthError::CredentialStoreError(message)
}

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.load_envelope().map_err(store_error)?.map(|g| g.credentials))
    }

    /// Replace the stored credentials, keeping the envelope around them. There
    /// is no envelope to merge into before a login has written one.
    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let mut grant = self.load_envelope().map_err(store_error)?.ok_or_else(|| {
            store_error(format!("{} has no stored grant to update; sign in first", self.name))
        })?;
        grant.credentials = credentials;
        // A failed write is held in memory (and logged): the refresh already
        // happened and its rotated token must stay usable.
        let _ = self.persist_or_hold(grant);
        Ok(())
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.delete_envelope().map(|_| ()).map_err(store_error)
    }

    /// Forget a refresh token the server called dead, unless a newer grant has
    /// replaced it since, so it is not sent again.
    async fn on_refresh_token_rejected(&self, rejected: &StoredCredentials) -> Result<(), AuthError> {
        use oauth2::TokenResponse as _;
        let Some(mut grant) = self.load_envelope().map_err(store_error)? else {
            return Ok(());
        };
        let current = grant.credentials.token_response.as_ref().and_then(|t| t.refresh_token());
        let spent = rejected.token_response.as_ref().and_then(|t| t.refresh_token());
        let same = grant.credentials.client_id == rejected.client_id
            && matches!((current, spent), (Some(a), Some(b)) if a.secret() == b.secret());
        if same {
            grant.credentials.token_response = None;
            grant.credentials.token_received_at = None;
            self.persist_or_hold(grant).map_err(store_error)?;
        }
        Ok(())
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(Some(CredentialRefreshGuard::new(self.gate.lock.clone().lock_owned().await)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::auth::OAuthTokenResponse;

    fn token(access: &str, refresh: Option<&str>) -> OAuthTokenResponse {
        let mut body = serde_json::json!({"access_token": access, "token_type": "Bearer", "expires_in": 3600});
        if let Some(r) = refresh {
            body["refresh_token"] = r.into();
        }
        serde_json::from_value(body).unwrap()
    }

    fn grant(url: &str, access: &str, refresh: Option<&str>) -> StoredMcpGrant {
        StoredMcpGrant {
            version: GRANT_VERSION,
            server_url: url.into(),
            credentials: StoredCredentials::new("client-1".into(), Some(token(access, refresh)), vec!["read".into()], Some(1_000)),
            dcr_client_secret: Some("dcr-secret".into()),
            redirect_uri: Some("http://127.0.0.1:1456/mcp/callback".into()),
            metadata: Some(serde_json::from_value(serde_json::json!({
                "authorization_endpoint": "https://as.example/authorize",
                "token_endpoint": "https://as.example/token",
                "issuer": "https://as.example",
                "token_endpoint_auth_methods_supported": ["client_secret_basic"],
            })).unwrap()),
            resource: Some("https://mcp.example/mcp".into()),
        }
    }

    fn refresh_of(g: &StoredMcpGrant) -> Option<String> {
        use oauth2::TokenResponse as _;
        g.credentials.token_response.as_ref()?.refresh_token().map(|r| r.secret().clone())
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn on_disk(store: &FileCredentialStore) -> StoredMcpGrant {
        serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap()
    }

    #[test]
    fn server_names_cannot_leave_the_directory() {
        for ok in ["exa", "my-server_1", "a.b"] {
            assert!(check_server_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".hidden", "..", "../x", "a/b", "a b", "naïve", "a\0b"] {
            assert!(check_server_name(bad).is_err(), "{bad:?}");
        }
        let tmp = tempfile::tempdir().unwrap();
        assert!(FileCredentialStore::new(tmp.path(), "../x").is_err());
    }

    /// A write is 0600 in a 0700 directory and leaves no temporary file.
    #[test]
    fn a_write_is_private_and_leaves_no_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mcp-credentials");
        let store = FileCredentialStore::new(&dir, "exa").unwrap();
        assert!(store.load_envelope().unwrap().is_none());
        assert!(!dir.exists(), "a read creates nothing");

        store.save_envelope(&grant("https://a/mcp", "a1", Some("r1"))).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("exa.json")), 0o600);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("exa.json")]);

        // A looser existing file is replaced at 0600; a looser dir is tightened.
        std::fs::set_permissions(dir.join("exa.json"), std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        store.save_envelope(&grant("https://a/mcp", "a2", Some("r2"))).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("exa.json")), 0o600);
        assert_eq!(refresh_of(&store.load_envelope().unwrap().unwrap()).as_deref(), Some("r2"));
    }

    #[test]
    fn a_symlinked_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = FileCredentialStore::new(&link, "exa").unwrap();
        assert!(store.save_envelope(&grant("https://a", "a", None)).unwrap_err().contains("symlink"));
        assert!(store.load_envelope().unwrap_err().contains("symlink"));
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
    }

    #[test]
    fn a_symlinked_grant_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::write(&elsewhere, "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, tmp.path().join("exa.json")).unwrap();
        assert!(store.load_envelope().unwrap_err().contains("symlink"));
    }

    #[test]
    fn a_wrong_version_or_garbage_is_loud() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        std::fs::write(store.path(), "not json").unwrap();
        assert!(store.load_envelope().unwrap_err().contains("is not an MCP grant"));
        let mut g = grant("https://a", "a", None);
        g.version = 99;
        std::fs::write(store.path(), serde_json::to_vec(&g).unwrap()).unwrap();
        assert!(store.load_envelope().unwrap_err().contains("version 99"));
    }

    /// rmcp's refresh `save` replaces only the credentials: the server URL,
    /// DCR secret, redirect URI, metadata and resource survive it.
    #[tokio::test]
    async fn save_keeps_the_envelope_around_the_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        store.save_envelope(&grant("https://a/mcp", "a1", Some("r1"))).unwrap();

        let rotated = StoredCredentials::new("client-1".into(), Some(token("a2", Some("r2"))), vec!["read".into()], Some(2_000));
        store.save(rotated).await.unwrap();

        let saved = on_disk(&store);
        assert_eq!(refresh_of(&saved).as_deref(), Some("r2"));
        assert_eq!(saved.credentials.token_received_at, Some(2_000));
        assert_eq!(saved.server_url, "https://a/mcp");
        assert_eq!(saved.dcr_client_secret.as_deref(), Some("dcr-secret"));
        assert_eq!(saved.redirect_uri.as_deref(), Some("http://127.0.0.1:1456/mcp/callback"));
        assert_eq!(saved.resource.as_deref(), Some("https://mcp.example/mcp"));
        let md = saved.metadata.unwrap();
        assert_eq!(md.token_endpoint, "https://as.example/token");
        assert!(md.additional_fields.contains_key("token_endpoint_auth_methods_supported"));
    }

    #[tokio::test]
    async fn save_without_a_login_is_an_error_not_a_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        let creds = StoredCredentials::new("c".into(), Some(token("a", None)), vec![], None);
        assert!(matches!(store.save(creds).await, Err(AuthError::CredentialStoreError(_))));
        assert!(!store.path().exists());
    }

    /// A rotated grant whose write fails is kept and served, so the spent
    /// token on disk is never read back; the next good write replaces it.
    #[tokio::test]
    async fn an_unsaved_refresh_is_kept_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("creds");
        let store = FileCredentialStore::new(&dir, "exa").unwrap();
        store.save_envelope(&grant("https://a/mcp", "a1", Some("r1"))).unwrap();

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let rotated = StoredCredentials::new("client-1".into(), Some(token("a2", Some("r2"))), vec![], Some(2_000));
        let saved = store.save(rotated).await;
        let during = store.load().await;
        let held = store.load_envelope();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        saved.unwrap();
        assert_eq!(during.unwrap().unwrap().token_received_at, Some(2_000));
        let held = held.unwrap().unwrap();
        assert_eq!(refresh_of(&held).as_deref(), Some("r2"));
        assert_eq!(held.server_url, "https://a/mcp", "the envelope survives in memory too");
        assert_eq!(refresh_of(&on_disk(&store)).as_deref(), Some("r1"), "the disk still holds the spent token");

        // The directory is writable again: the next save lands and clears the hold.
        let again = StoredCredentials::new("client-1".into(), Some(token("a3", Some("r3"))), vec![], Some(3_000));
        store.save(again).await.unwrap();
        assert_eq!(refresh_of(&on_disk(&store)).as_deref(), Some("r3"));
    }

    /// The guard serializes concurrent refreshers, across stores that share a gate.
    #[tokio::test]
    async fn the_refresh_guard_serializes_tasks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let gate = Arc::new(ServerGate::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let max_inside = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..6)
            .map(|_| {
                let store = FileCredentialStore::with_gate(tmp.path(), "exa", gate.clone()).unwrap();
                let (inside, max_inside) = (inside.clone(), max_inside.clone());
                tokio::spawn(async move {
                    let _guard = store.acquire_refresh_guard().await.unwrap().expect("a guard");
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inside.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1);
    }

    /// `load` and `save` take no lock: a refresh holding the guard can call both.
    #[tokio::test]
    async fn load_and_save_work_under_the_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        store.save_envelope(&grant("https://a", "a1", Some("r1"))).unwrap();
        let _guard = store.acquire_refresh_guard().await.unwrap();
        let wait = std::time::Duration::from_secs(2);
        let creds = tokio::time::timeout(wait, store.load()).await.unwrap().unwrap().unwrap();
        tokio::time::timeout(wait, store.save(creds)).await.unwrap().unwrap();
    }

    /// A definitive `invalid_grant` clears the spent token, keeps the client
    /// registration, and leaves a newer grant alone.
    #[tokio::test]
    async fn a_rejected_refresh_token_is_forgotten_only_if_still_current() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        store.save_envelope(&grant("https://a/mcp", "a1", Some("r1"))).unwrap();
        let current = store.load().await.unwrap().unwrap();

        // The token that was rejected has since been replaced: nothing changes.
        let stale = StoredCredentials::new("client-1".into(), Some(token("a0", Some("r0"))), vec![], None);
        store.on_refresh_token_rejected(&stale).await.unwrap();
        assert_eq!(refresh_of(&store.load_envelope().unwrap().unwrap()).as_deref(), Some("r1"));

        // A different client's rejection is not ours either.
        let other = StoredCredentials::new("client-2".into(), current.token_response.clone(), vec![], None);
        store.on_refresh_token_rejected(&other).await.unwrap();
        assert!(store.load_envelope().unwrap().unwrap().credentials.token_response.is_some());

        store.on_refresh_token_rejected(&current).await.unwrap();
        let after = store.load_envelope().unwrap().unwrap();
        assert!(after.credentials.token_response.is_none());
        assert_eq!(after.credentials.client_id, "client-1");
        assert_eq!(after.dcr_client_secret.as_deref(), Some("dcr-secret"));
        assert_eq!(after.server_url, "https://a/mcp");
        assert!(on_disk(&store).credentials.token_response.is_none());
    }

    #[tokio::test]
    async fn clear_and_delete_remove_the_grant_and_any_unsaved_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(tmp.path(), "exa").unwrap();
        assert!(!store.delete_envelope().unwrap());
        store.save_envelope(&grant("https://a", "a", Some("r"))).unwrap();
        assert!(store.delete_envelope().unwrap());
        assert!(store.load_envelope().unwrap().is_none());
        store.save_envelope(&grant("https://a", "a", Some("r"))).unwrap();
        store.clear().await.unwrap();
        assert!(!store.path().exists());
    }

    #[test]
    fn debug_never_prints_secrets() {
        let g = grant("https://a", "access-secret", Some("refresh-secret"));
        let shown = format!("{g:?}");
        for secret in ["dcr-secret", "access-secret", "refresh-secret"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}
