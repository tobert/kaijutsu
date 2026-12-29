//! SSH client for kaijutsu server connection
//!
//! Supports multiple authentication methods:
//! - SSH agent (default, tries all keys in agent)
//! - Key file (loads from disk, optional passphrase)
//! - In-memory key (for testing with ephemeral keys)
//!
//! The connection opens a session channel bound to `kaijutsu-ui`
//! (`SSH_UI_SUBSYSTEM`) and multiplexes `kaijutsu-console`, `kaijutsu-control`,
//! `kaijutsu-audio`, `kaijutsu-video`, `kaijutsu-xr`, `sftp`, and
//! `kaijutsu-share` over the same authenticated SSH handle.

use std::path::PathBuf;
use std::sync::Arc;

use russh::client::{self, Config, Handle};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use russh::{Channel, Disconnect};

use kaijutsu_types::SSH_UI_SUBSYSTEM;

use crate::constants::{
    DEFAULT_SSH_HOST, DEFAULT_SSH_PORT, SSH_INACTIVITY_TIMEOUT, SSH_KEEPALIVE_INTERVAL,
    SSH_KEEPALIVE_MAX,
};

/// Source for SSH authentication keys
#[derive(Debug, Clone, Default)]
pub enum KeySource {
    /// Use SSH agent (default) - tries all keys in the agent
    #[default]
    Agent,
    /// Use one SSH agent identity selected by OpenSSH `SHA256:<base64>`
    /// fingerprint (`ssh-add -l`), failing rather than falling back to another key.
    AgentKey { fingerprint: String },
    /// Load key from file, with optional passphrase
    File {
        path: PathBuf,
        passphrase: Option<String>,
    },
    /// Use an in-memory private key (for testing)
    InMemory(Arc<PrivateKey>),
}

impl KeySource {
    /// Select one SSH agent identity by its `SHA256:<base64>` fingerprint.
    pub fn agent_key(fingerprint: impl Into<String>) -> Self {
        Self::AgentKey {
            fingerprint: fingerprint.into(),
        }
    }

    /// Generate an ephemeral Ed25519 key in memory (useful for tests)
    pub fn ephemeral() -> Self {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("Failed to generate ephemeral key");
        Self::InMemory(Arc::new(key))
    }

    /// Load a key from a file path
    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        Self::File {
            path: path.into(),
            passphrase: None,
        }
    }

    /// Load a key from a file with passphrase
    pub fn from_file_with_passphrase(
        path: impl Into<PathBuf>,
        passphrase: impl Into<String>,
    ) -> Self {
        Self::File {
            path: path.into(),
            passphrase: Some(passphrase.into()),
        }
    }
    /// Load a key from an OpenSSH private key string in memory (for example,
    /// decrypted from Android Keystore without writing plaintext to disk).
    pub fn from_openssh_str(pem: &str, passphrase: Option<&str>) -> Result<Self, SshError> {
        let key = russh::keys::decode_secret_key(pem, passphrase)
            .map_err(|e| SshError::KeyLoadFailed(e.to_string()))?;
        Ok(Self::InMemory(Arc::new(key)))
    }
}

/// How the SSH client verifies the server's host key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// Trust On First Use via `~/.ssh/known_hosts`.
    #[default]
    DefaultKnownHosts,
    /// Trust On First Use via an explicit `known_hosts` file path
    /// (for platforms without a standard `~/.ssh`, such as Android).
    KnownHostsFile(PathBuf),
    /// Accept only a server key matching this exact OpenSSH `SHA256:<base64>`
    /// fingerprint; refuse any other key.
    PinnedFingerprint(String),
    /// Accept any server key without verification (`--insecure` / throwaway tests).
    AcceptAny,
}

impl HostKeyPolicy {
    /// Map a CLI `--insecure` flag onto the host-key policy.
    pub fn from_insecure(insecure: bool) -> Self {
        if insecure {
            Self::AcceptAny
        } else {
            Self::DefaultKnownHosts
        }
    }

    /// Verify a server public key directly against this policy.
    pub fn verify_public_key(
        &self,
        host: &str,
        port: u16,
        server_public_key: &PublicKey,
    ) -> Result<(), SshError> {
        verify_host_key(host, port, self, server_public_key)
    }
}

/// Errors returned when resolving CLI host-key verification flags.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostKeyPolicyError {
    /// `--pin-host-key` was given as the empty string.
    #[error("--pin-host-key must name an OpenSSH SHA256:<base64> fingerprint, not the empty string")]
    EmptyPin,
    /// `--pin-host-key` did not match `SHA256:<digest>` (case-insensitive prefix).
    #[error(
        "--pin-host-key '{value}' is not a valid SHA256 fingerprint; expected 'SHA256:<base64>'"
    )]
    InvalidPinFormat { value: String },
    /// `--known-hosts` was given as the empty string.
    #[error("--known-hosts must name a file path, not the empty string")]
    EmptyKnownHosts,
    /// More than one of `--insecure`, `--pin-host-key`, or `--known-hosts` was set.
    #[error(
        "{flags} are mutually exclusive; pass at most one host-key verification policy"
    )]
    ConflictingFlags { flags: String },
}

/// Normalize an OpenSSH SHA-256 fingerprint (`SHA256:<base64>` or `sha256:<base64>`,
/// case-insensitive prefix) to canonical `SHA256:<base64>`, validating that the
/// digest is valid base64 decoding to exactly 32 bytes.
pub fn normalize_sha256_fingerprint(raw: &str) -> Result<String, HostKeyPolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostKeyPolicyError::EmptyPin);
    }
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("sha256:") {
        return Err(HostKeyPolicyError::InvalidPinFormat {
            value: raw.to_string(),
        });
    }
    let rest = &trimmed[7..];
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return Err(HostKeyPolicyError::InvalidPinFormat {
            value: raw.to_string(),
        });
    }
    let canonical_input = format!("SHA256:{rest}");
    let parsed: russh::keys::ssh_key::Fingerprint = canonical_input
        .parse()
        .map_err(|_| HostKeyPolicyError::InvalidPinFormat {
            value: raw.to_string(),
        })?;
    match parsed {
        russh::keys::ssh_key::Fingerprint::Sha256(_) => Ok(parsed.to_string()),
        _ => Err(HostKeyPolicyError::InvalidPinFormat {
            value: raw.to_string(),
        }),
    }
}

/// Resolve CLI host-key flags (`--insecure`, `--pin-host-key`, `--known-hosts`)
/// into a [`HostKeyPolicy`]. Refuses mutually conflicting flags and empty or
/// malformed values loudly instead of silently choosing one.
pub fn resolve_host_key_policy(
    insecure: bool,
    pin_host_key: Option<String>,
    known_hosts: Option<PathBuf>,
) -> Result<HostKeyPolicy, HostKeyPolicyError> {
    let mut set = Vec::new();
    if insecure {
        set.push("--insecure");
    }
    if pin_host_key.is_some() {
        set.push("--pin-host-key");
    }
    if known_hosts.is_some() {
        set.push("--known-hosts");
    }
    if set.len() > 1 {
        return Err(HostKeyPolicyError::ConflictingFlags {
            flags: set.join(" and "),
        });
    }
    if insecure {
        return Ok(HostKeyPolicy::AcceptAny);
    }
    if let Some(pin) = pin_host_key {
        let normalized = normalize_sha256_fingerprint(&pin)?;
        return Ok(HostKeyPolicy::PinnedFingerprint(normalized));
    }
    if let Some(path) = known_hosts {
        if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
            return Err(HostKeyPolicyError::EmptyKnownHosts);
        }
        return Ok(HostKeyPolicy::KnownHostsFile(path));
    }
    Ok(HostKeyPolicy::DefaultKnownHosts)
}

/// `--insecure` / `--pin-host-key` / `--known-hosts`, shared across SSH client
/// binaries. Flatten into a `clap::Parser` struct with `#[command(flatten)]`.
#[cfg(feature = "cli")]
#[derive(clap::Args, Debug, Clone, Default)]
pub struct HostKeyArgs {
    /// Accept the server host key without checking known_hosts (testing only).
    /// Mutually exclusive with `--pin-host-key` and `--known-hosts`.
    #[arg(long, conflicts_with_all = ["pin_host_key", "known_hosts"])]
    pub insecure: bool,

    /// Require the server host key to match this exact OpenSSH `SHA256:<base64>`
    /// fingerprint (case-insensitive `SHA256:` prefix). Mutually exclusive with
    /// `--insecure` and `--known-hosts`.
    #[arg(long, value_name = "SHA256:...", conflicts_with_all = ["insecure", "known_hosts"])]
    pub pin_host_key: Option<String>,

    /// Verify and learn the server host key using this `known_hosts` file instead
    /// of `~/.ssh/known_hosts`. Mutually exclusive with `--insecure` and
    /// `--pin-host-key`.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["insecure", "pin_host_key"])]
    pub known_hosts: Option<PathBuf>,
}

#[cfg(feature = "cli")]
impl HostKeyArgs {
    /// Resolve these flags into a [`HostKeyPolicy`].
    pub fn host_key_policy(&self) -> Result<HostKeyPolicy, HostKeyPolicyError> {
        resolve_host_key_policy(
            self.insecure,
            self.pin_host_key.clone(),
            self.known_hosts.clone(),
        )
    }
}

/// SSH connection configuration
#[derive(Debug, Clone)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub key_source: KeySource,
    /// Host-key verification policy. Defaults to
    /// [`HostKeyPolicy::DefaultKnownHosts`] (TOFU via `~/.ssh/known_hosts`).
    pub host_key_policy: HostKeyPolicy,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_SSH_HOST.into(),
            port: DEFAULT_SSH_PORT,
            username: whoami::username(),
            key_source: KeySource::Agent,
            host_key_policy: HostKeyPolicy::DefaultKnownHosts,
        }
    }
}

/// Verify a server's public key against `policy`.
fn verify_host_key(
    host: &str,
    port: u16,
    policy: &HostKeyPolicy,
    server_public_key: &PublicKey,
) -> Result<(), SshError> {
    use russh::keys::known_hosts;

    let fingerprint = server_public_key.fingerprint(HashAlg::Sha256).to_string();

    match policy {
        HostKeyPolicy::AcceptAny => {
            log::warn!(
                "INSECURE: accepting server key without verification: {}",
                fingerprint
            );
            Ok(())
        }
        HostKeyPolicy::PinnedFingerprint(expected) => {
            let normalized_expected = normalize_sha256_fingerprint(expected)
                .map_err(|e| SshError::HostKeyVerificationFailed(e.to_string()))?;
            if fingerprint == normalized_expected {
                log::info!(
                    "Server key matched pinned fingerprint for {}:{} ({})",
                    host,
                    port,
                    fingerprint
                );
                Ok(())
            } else {
                Err(SshError::HostKeyMismatch {
                    host: host.to_string(),
                    port,
                    fingerprint,
                    known_hosts_path: format!("pinned ({normalized_expected})"),
                    line: 0,
                })
            }
        }
        HostKeyPolicy::KnownHostsFile(path) => {
            match known_hosts::check_known_hosts_path(host, port, server_public_key, path) {
                Ok(true) => {
                    log::info!(
                        "Server key verified for {}:{} ({})",
                        host,
                        port,
                        fingerprint
                    );
                    Ok(())
                }
                Ok(false) => {
                    log::info!(
                        "First connection to {}:{}, trusting server key: {}",
                        host,
                        port,
                        fingerprint
                    );
                    known_hosts::learn_known_hosts_path(host, port, server_public_key, path)
                        .map_err(|e| {
                            SshError::HostKeyVerificationFailed(format!(
                                "Failed to save server key to {}: {}",
                                path.display(),
                                e
                            ))
                        })?;
                    Ok(())
                }
                Err(russh::keys::Error::KeyChanged { line }) => Err(SshError::HostKeyMismatch {
                    host: host.to_string(),
                    port,
                    fingerprint,
                    known_hosts_path: path.display().to_string(),
                    line,
                }),
                Err(e) => Err(SshError::HostKeyVerificationFailed(format!(
                    "Failed to verify server key for {}:{}: {}",
                    host, port, e
                ))),
            }
        }
        HostKeyPolicy::DefaultKnownHosts => {
            match known_hosts::check_known_hosts(host, port, server_public_key) {
                Ok(true) => {
                    log::info!(
                        "Server key verified for {}:{} ({})",
                        host,
                        port,
                        fingerprint
                    );
                    Ok(())
                }
                Ok(false) => {
                    log::info!(
                        "First connection to {}:{}, trusting server key: {}",
                        host,
                        port,
                        fingerprint
                    );
                    if let Err(e) = known_hosts::learn_known_hosts(host, port, server_public_key) {
                        log::warn!(
                            "Failed to save server key to known_hosts: {}. \
                             Connection will proceed but key won't be remembered.",
                            e
                        );
                    }
                    Ok(())
                }
                Err(russh::keys::Error::KeyChanged { line }) => {
                    let path = home::home_dir()
                        .map(|h| h.join(".ssh/known_hosts"))
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.ssh/known_hosts".into());
                    Err(SshError::HostKeyMismatch {
                        host: host.to_string(),
                        port,
                        fingerprint,
                        known_hosts_path: path,
                        line,
                    })
                }
                Err(e) => Err(SshError::HostKeyVerificationFailed(format!(
                    "Failed to verify server key for {}:{}: {}",
                    host, port, e
                ))),
            }
        }
    }
}

/// Client handler for russh - handles server key verification
struct ClientHandler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
    server_key: Option<PublicKey>,
}

impl client::Handler for ClientHandler {
    type Error = SshError;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let server_public_key = server_public_key.public_key();
        self.server_key = Some(server_public_key.clone());
        verify_host_key(&self.host, self.port, &self.policy, &server_public_key)?;
        Ok(true)
    }
}

/// SSH client wrapper
pub struct SshClient {
    config: SshConfig,
    session: Option<Handle<ClientHandler>>,
}

impl SshClient {
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            session: None,
        }
    }

    /// Connect to the server and bind a channel to the Cap'n Proto UI RPC
    /// subsystem. Convenience wrapper over [`connect_subsystem`] with
    /// `SSH_UI_SUBSYSTEM`.
    ///
    /// [`connect_subsystem`]: Self::connect_subsystem
    pub async fn connect(&mut self) -> Result<Channel<client::Msg>, SshError> {
        self.connect_subsystem(SSH_UI_SUBSYSTEM).await
    }

    /// Connect, authenticate, then open one session channel and bind it to the
    /// named SSH subsystem, returning the bound channel ready for
    /// `into_stream()`.
    ///
    /// The server stashes each channel at open and only attaches a handler once
    /// it sees the named subsystem request, so the request must precede any
    /// streaming. `want_reply=true` doesn't surface as an error on this call
    /// (russh returns `Ok` once the request is sent) — it obliges the *server*
    /// to explicitly accept (`channel_success`) or refuse (`channel_failure` +
    /// close). On refusal the server closes the channel, so the first message
    /// over the returned channel fails fast instead of hanging on a handler that
    /// will never exist. This is the seam every kaijutsu-native subsystem tenant
    /// requests through.
    pub async fn connect_subsystem(
        &mut self,
        subsystem: &str,
    ) -> Result<Channel<client::Msg>, SshError> {
        let config = russh_config();

        let handler = ClientHandler {
            host: self.config.host.clone(),
            port: self.config.port,
            policy: self.config.host_key_policy.clone(),
            server_key: None,
        };
        let addr = (self.config.host.as_str(), self.config.port);
        // Preserve `SshError::HostKeyMismatch` / `HostKeyVerificationFailed`
        // directly from `ClientHandler` so `is_permanent()` stays true and
        // `RpcActor` transitions to `Terminal` instead of retrying forever.
        let mut session = client::connect(Arc::new(config), addr, handler).await?;

        log::info!(
            "Connected to {}:{}, attempting authentication",
            self.config.host,
            self.config.port
        );

        // Authenticate based on key source
        match &self.config.key_source {
            KeySource::Agent => {
                self.auth_with_agent(&mut session).await?;
            }
            KeySource::AgentKey { fingerprint } => {
                self.auth_with_agent_key(&mut session, fingerprint).await?;
            }
            KeySource::File { path, passphrase } => {
                self.auth_with_file(&mut session, path, passphrase.as_deref())
                    .await?;
            }
            KeySource::InMemory(key) => {
                self.auth_with_key(&mut session, Arc::clone(key)).await?;
            }
        }

        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| SshError::ChannelFailed(format!("channel open: {}", e)))?;

        channel
            .request_subsystem(true, subsystem)
            .await
            .map_err(|e| SshError::ChannelFailed(format!("subsystem {}: {}", subsystem, e)))?;

        log::info!("Opened channel and requested {} subsystem", subsystem);
        self.session = Some(session);

        Ok(channel)
    }

    /// Connect to the server and bind a channel to the Cap'n Proto audio rig
    /// subsystem (`kaijutsu-audio`), awaiting the server's explicit subsystem
    /// admission reply so a refusal surfaces immediately as
    /// [`SshError::SubsystemRefused`] (permanent) rather than a transient EOF.
    pub async fn connect_audio(&mut self) -> Result<Channel<client::Msg>, SshError> {
        let mut channel = self
            .connect_subsystem(kaijutsu_types::SSH_AUDIO_SUBSYSTEM)
            .await?;
        match channel.wait().await {
            Some(russh::ChannelMsg::Success) => Ok(channel),
            Some(russh::ChannelMsg::Failure) => Err(SshError::SubsystemRefused {
                subsystem: kaijutsu_types::SSH_AUDIO_SUBSYSTEM.to_string(),
            }),
            other => Err(SshError::ChannelFailed(format!(
                "subsystem {}: unexpected handshake reply {other:?}",
                kaijutsu_types::SSH_AUDIO_SUBSYSTEM
            ))),
        }
    }

    /// Open an additional SSH subsystem channel over the existing authenticated
    /// SSH connection (e.g. `kaijutsu-console`, `kaijutsu-control`,
    /// `kaijutsu-audio`). Fails loudly if not connected or if the server
    /// rejects the subsystem request at handshake.
    pub async fn open_subsystem(
        &self,
        subsystem: &str,
    ) -> Result<Channel<client::Msg>, SshError> {
        let session = self
            .session
            .as_ref()
            .ok_or(SshError::Disconnected)?;
        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|e| SshError::ChannelFailed(format!("channel open ({subsystem}): {e}")))?;
        channel
            .request_subsystem(true, subsystem)
            .await
            .map_err(|e| SshError::ChannelFailed(format!("subsystem {subsystem} refused: {e}")))?;
        match channel.wait().await {
            Some(russh::ChannelMsg::Success) => Ok(channel),
            Some(russh::ChannelMsg::Failure) => Err(SshError::SubsystemRefused {
                subsystem: subsystem.to_string(),
            }),
            other => Err(SshError::ChannelFailed(format!(
                "subsystem {subsystem}: unexpected handshake reply {other:?}"
            ))),
        }
    }

    /// Authenticate using SSH agent
    async fn auth_with_agent(&self, session: &mut Handle<ClientHandler>) -> Result<(), SshError> {
        let mut agent = AgentClient::connect_env()
            .await
            .map_err(|e| SshError::AgentFailed(e.to_string()))?;

        let keys = agent
            .request_identities()
            .await
            .map_err(|e| SshError::AgentFailed(e.to_string()))?;

        if keys.is_empty() {
            return Err(SshError::NoKeysAvailable);
        }

        log::info!("Found {} keys in SSH agent", keys.len());

        for key in &keys {
            log::debug!("Trying key: {}", key.public_key().fingerprint(HashAlg::Sha256));

            let hash_alg = session
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten();

            let result = session
                .authenticate_publickey_with(
                    &self.config.username,
                    key.public_key().into_owned(),
                    hash_alg,
                    &mut agent,
                )
                .await;

            match result {
                Ok(auth_result) if auth_result.success() => {
                    log::info!(
                        "Authenticated (ssh user {}) with key {}; the kernel resolves the \
                         principal from the key",
                        self.config.username,
                        key.public_key().fingerprint(HashAlg::Sha256)
                    );
                    return Ok(());
                }
                Ok(_) => {
                    log::debug!("Key rejected, trying next...");
                }
                Err(e) => {
                    log::warn!("Auth error with key: {}", e);
                }
            }
        }

        Err(SshError::AuthFailed("No keys accepted by server".into()))
    }

    /// Authenticate using exactly one SSH agent identity, matched by
    /// fingerprint. Unlike [`auth_with_agent`](Self::auth_with_agent), a
    /// non-matching fingerprint never falls through to trying another
    /// identity — it fails, naming the fingerprint asked for and how many
    /// identities the agent offered.
    async fn auth_with_agent_key(
        &self,
        session: &mut Handle<ClientHandler>,
        fingerprint: &str,
    ) -> Result<(), SshError> {
        let mut agent = AgentClient::connect_env()
            .await
            .map_err(|e| SshError::AgentFailed(e.to_string()))?;

        let identities = agent
            .request_identities()
            .await
            .map_err(|e| SshError::AgentFailed(e.to_string()))?;

        if identities.is_empty() {
            return Err(SshError::NoKeysAvailable);
        }

        let identity = find_agent_identity(&identities, fingerprint)?;
        let key = identity.public_key().into_owned();

        let hash_alg = session
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();

        let result = session
            .authenticate_publickey_with(&self.config.username, key, hash_alg, &mut agent)
            .await
            .map_err(|e| SshError::AuthFailed(e.to_string()))?;

        if result.success() {
            log::info!(
                "Authenticated (ssh user {}) with key {}; the kernel resolves the principal \
                 from the key",
                self.config.username,
                fingerprint
            );
            Ok(())
        } else {
            Err(SshError::AuthFailed(format!(
                "Key {} rejected by server",
                fingerprint
            )))
        }
    }

    /// Authenticate using a key file
    async fn auth_with_file(
        &self,
        session: &mut Handle<ClientHandler>,
        path: &PathBuf,
        passphrase: Option<&str>,
    ) -> Result<(), SshError> {
        let key = russh::keys::load_secret_key(path, passphrase)
            .map_err(|e| SshError::KeyLoadFailed(format!("{}: {}", path.display(), e)))?;

        self.auth_with_key(session, Arc::new(key)).await
    }

    /// Authenticate using an in-memory private key
    async fn auth_with_key(
        &self,
        session: &mut Handle<ClientHandler>,
        key: Arc<PrivateKey>,
    ) -> Result<(), SshError> {
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256);
        log::debug!("Authenticating with key: {}", fingerprint);

        let hash_alg = session
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();

        let key_with_hash = PrivateKeyWithHashAlg::new(key, hash_alg);

        let result = session
            .authenticate_publickey(&self.config.username, key_with_hash)
            .await
            .map_err(|e| SshError::AuthFailed(e.to_string()))?;

        if result.success() {
            log::info!(
                "Authenticated (ssh user {}) with key {}; the kernel resolves the principal \
                 from the key",
                self.config.username,
                fingerprint
            );
            Ok(())
        } else {
            Err(SshError::AuthFailed("Key rejected by server".into()))
        }
    }

    /// Disconnect from the server
    pub async fn disconnect(&mut self) -> Result<(), SshError> {
        if let Some(session) = self.session.take() {
            session
                .disconnect(Disconnect::ByApplication, "Client disconnecting", "en")
                .await
                .map_err(|e| SshError::ConnectionFailed(e.to_string()))?;
        }
        Ok(())
    }

    /// Check if connected
    pub fn is_connected(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| !s.is_closed())
            .unwrap_or(false)
    }
}

/// Select the one agent identity whose OpenSSH `SHA256:<base64>` fingerprint
/// equals `fingerprint`. Never picks a substitute: no match is a named error
/// rather than a fallback to the first (or any other) identity, since a
/// silent substitution would reconnect as a different principal than the one
/// asked for.
fn find_agent_identity<'a>(
    identities: &'a [AgentIdentity],
    fingerprint: &str,
) -> Result<&'a AgentIdentity, SshError> {
    identities
        .iter()
        .find(|identity| {
            identity.public_key().fingerprint(HashAlg::Sha256).to_string() == fingerprint
        })
        .ok_or_else(|| SshError::KeyNotFoundInAgent {
            fingerprint: fingerprint.to_string(),
            offered: identities.len(),
        })
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum SshError {
    #[error("Connection failed: {0}")]
    ConnectionFailed(String),
    #[error("Auth failed: {0}")]
    AuthFailed(String),
    #[error("Channel failed: {0}")]
    ChannelFailed(String),
    #[error("SSH subsystem {subsystem} refused by server")]
    SubsystemRefused { subsystem: String },
    #[error("SSH agent error: {0}")]
    AgentFailed(String),
    #[error("Failed to load key: {0}")]
    KeyLoadFailed(String),
    #[error("No SSH keys available in agent")]
    NoKeysAvailable,
    #[error("SSH agent does not hold key {fingerprint} ({offered} identities offered)")]
    KeyNotFoundInAgent { fingerprint: String, offered: usize },
    #[error("Disconnected")]
    Disconnected,
    #[error(
        "HOST KEY CHANGED for {host}:{port}! Server fingerprint: {fingerprint}. \
         If this is expected, remove the old entry from {known_hosts_path} line {line}"
    )]
    HostKeyMismatch {
        host: String,
        port: u16,
        fingerprint: String,
        known_hosts_path: String,
        line: usize,
    },
    #[error("Host key verification failed: {0}")]
    HostKeyVerificationFailed(String),
}

impl From<russh::Error> for SshError {
    fn from(e: russh::Error) -> Self {
        SshError::ConnectionFailed(e.to_string())
    }
}

impl SshError {
    /// Errors that won't get better by retrying (no agent, no keys, server
    /// rejected our key, host key mismatch). Callers use this to halt the
    /// reconnect loop and surface a sticky error to the user instead of
    /// burning CPU on attempts that will never succeed.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            SshError::AgentFailed(_)
                | SshError::NoKeysAvailable
                | SshError::KeyNotFoundInAgent { .. }
                | SshError::AuthFailed(_)
                | SshError::KeyLoadFailed(_)
                | SshError::HostKeyMismatch { .. }
                | SshError::HostKeyVerificationFailed(_)
                | SshError::SubsystemRefused { .. }
        )
    }
}

/// The russh settings every connection runs with.
fn russh_config() -> Config {
    Config {
        inactivity_timeout: Some(SSH_INACTIVITY_TIMEOUT),
        keepalive_interval: Some(SSH_KEEPALIVE_INTERVAL),
        keepalive_max: SSH_KEEPALIVE_MAX,
        // Interactive traffic: one keystroke is one small RPC write, and
        // Nagle would hold it until the previous write is acknowledged,
        // which delayed ACK can stretch to 40ms.
        nodelay: true,
        ..<_>::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_disable_nagle() {
        assert!(russh_config().nodelay, "keystroke-sized writes must not wait on Nagle");
    }

    #[test]
    fn agent_missing_is_permanent() {
        let e = SshError::AgentFailed("Environment variable `SSH_AUTH_SOCK` not found".into());
        assert!(e.is_permanent());
    }

    #[test]
    fn no_keys_is_permanent() {
        assert!(SshError::NoKeysAvailable.is_permanent());
    }

    #[test]
    fn key_rejected_is_permanent() {
        assert!(SshError::AuthFailed("Key rejected by server".into()).is_permanent());
    }

    #[test]
    fn host_key_mismatch_is_permanent() {
        let e = SshError::HostKeyMismatch {
            host: "localhost".into(),
            port: 2222,
            fingerprint: "SHA256:abc".into(),
            known_hosts_path: "~/.ssh/known_hosts".into(),
            line: 1,
        };
        assert!(e.is_permanent());
    }

    #[test]
    fn connection_refused_is_transient() {
        let e = SshError::ConnectionFailed("Connection refused".into());
        assert!(!e.is_permanent());
    }

    #[test]
    fn channel_failure_is_transient() {
        assert!(!SshError::ChannelFailed("rpc: closed".into()).is_permanent());
    }

    #[test]
    fn disconnected_is_transient() {
        assert!(!SshError::Disconnected.is_permanent());
    }

    /// Ground truth from a real `ssh-keygen -E sha256 -lf` run against a
    /// generated Ed25519 key — pins the exact algorithm and string format
    /// (`SHA256:<base64, no padding>`) that `find_agent_identity` and the
    /// server's `credentials` table (`auth_db.rs`) both compute by calling
    /// the identical `PublicKey::fingerprint(HashAlg::Sha256)` from the same
    /// `russh` version. Since both sides are one function in one crate
    /// version (single `Cargo.lock` entry), agreement is structural; this
    /// test guards the format itself against drifting from what `ssh-add -l`
    /// prints.
    #[test]
    fn fingerprint_matches_ssh_keygen_sha256_format() {
        const PUBKEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPB7ZADWggFejQHEymlA5jP+cnlNvlyGrI7YFKoBFAZh kaijutsu-test";
        const EXPECTED_FINGERPRINT: &str = "SHA256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";

        let key = PublicKey::from_openssh(PUBKEY).expect("parse test pubkey");
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();

        assert_eq!(fingerprint, EXPECTED_FINGERPRINT);
    }

    fn identity_with_fingerprint() -> (AgentIdentity, String) {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("generate test key");
        let public = key.public_key().clone();
        let fingerprint = public.fingerprint(HashAlg::Sha256).to_string();
        (AgentIdentity::from(public), fingerprint)
    }

    #[test]
    fn find_agent_identity_selects_the_matching_fingerprint_not_the_first() {
        let (decoy, _decoy_fp) = identity_with_fingerprint();
        let (target, target_fp) = identity_with_fingerprint();
        let identities = vec![decoy, target];

        let found = find_agent_identity(&identities, &target_fp).expect("must find target");

        // A mutation that falls back to `identities[0]` (the decoy) must
        // turn this red: assert the exact fingerprint, not merely `is_ok`.
        assert_eq!(
            found.public_key().fingerprint(HashAlg::Sha256).to_string(),
            target_fp
        );
    }

    #[test]
    fn find_agent_identity_never_falls_back_when_nothing_matches() {
        let (a, _fp_a) = identity_with_fingerprint();
        let (b, _fp_b) = identity_with_fingerprint();
        let identities = vec![a, b];
        let wanted = "SHA256:doesnotexistinthisagent0000000000000000000";

        let err = find_agent_identity(&identities, wanted).expect_err("no key should match");

        match err {
            SshError::KeyNotFoundInAgent {
                fingerprint,
                offered,
            } => {
                assert_eq!(fingerprint, wanted, "error must name the fingerprint asked for");
                assert_eq!(offered, 2, "error must name how many identities the agent offered");
            }
            other => panic!("expected KeyNotFoundInAgent, got {other:?}"),
        }
    }

    /// `load_secret_key` is the exact primitive `auth_with_file` calls. An
    /// encrypted key with no passphrase must return an error synchronously —
    /// there is no stdin prompt anywhere in this path — never hang waiting
    /// for interactive input.
    #[test]
    fn encrypted_key_file_without_passphrase_fails_without_prompting() {
        use russh::keys::ssh_key::LineEnding;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("id_ed25519");

        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("generate test key");
        let encrypted = key
            .encrypt(&mut rand::rng(), "correct horse battery staple")
            .expect("encrypt test key");
        let pem = encrypted.to_openssh(LineEnding::LF).expect("serialize encrypted key");
        std::fs::write(&path, pem.as_str()).expect("write encrypted key file");

        let err = russh::keys::load_secret_key(&path, None).expect_err(
            "an encrypted key with no passphrase must fail, not decode or prompt",
        );

        let message = err.to_string().to_lowercase();
        assert!(
            message.contains("encrypt"),
            "error should name encryption as the cause, got: {err}"
        );
    }

    #[test]
    fn known_hosts_file_policy_learns_verifies_and_rejects_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sub/known_hosts");
        let policy = HostKeyPolicy::KnownHostsFile(path.clone());

        let key1 = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("key1")
            .public_key()
            .clone();
        let key2 = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("key2")
            .public_key()
            .clone();

        // First use learns and writes the file.
        verify_host_key("ember.example", 2222, &policy, &key1).expect("first use learns");
        assert!(path.exists(), "known_hosts file should be created");

        // Second use with same key verifies.
        verify_host_key("ember.example", 2222, &policy, &key1).expect("second use verifies");

        // Different key fails loudly as HostKeyMismatch naming the file.
        let err = verify_host_key("ember.example", 2222, &policy, &key2)
            .expect_err("changed host key must fail");
        assert!(err.is_permanent());
        match err {
            SshError::HostKeyMismatch { known_hosts_path, .. } => {
                assert_eq!(known_hosts_path, path.display().to_string());
            }
            other => panic!("expected HostKeyMismatch, got {other:?}"),
        }
    }

    #[test]
    fn pinned_fingerprint_policy_accepts_exact_match_and_rejects_other() {
        let key1 = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("key1")
            .public_key()
            .clone();
        let key2 = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("key2")
            .public_key()
            .clone();
        let fp1 = key1.fingerprint(HashAlg::Sha256).to_string();
        let policy = HostKeyPolicy::PinnedFingerprint(fp1);

        verify_host_key("ember.example", 2222, &policy, &key1).expect("exact match succeeds");
        let err = verify_host_key("ember.example", 2222, &policy, &key2)
            .expect_err("non-matching fingerprint must fail");
        assert!(err.is_permanent());
        assert!(matches!(err, SshError::HostKeyMismatch { .. }));
    }

    #[test]
    fn from_openssh_str_loads_key_in_memory() {
        use russh::keys::ssh_key::LineEnding;

        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("gen key");
        let pem = key.to_openssh(LineEnding::LF).expect("to_openssh");
        let source = KeySource::from_openssh_str(pem.as_str(), None).expect("decode pem");
        assert!(matches!(source, KeySource::InMemory(_)));

        let err = KeySource::from_openssh_str("not-a-key", None).expect_err("invalid pem fails");
        assert!(err.is_permanent());
    }

    #[test]
    fn resolve_host_key_policy_handles_pin_known_hosts_insecure_and_conflicts() {
        const VALID_PIN: &str = "SHA256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";
        const LOWER_PIN: &str = "sha256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";
        const MIXED_PIN: &str = "Sha256:36I3B8xOMk3u4OY0+2bdYqwm420ECJ54esl4ZN79f/I";

        assert_eq!(
            resolve_host_key_policy(false, None, None).unwrap(),
            HostKeyPolicy::DefaultKnownHosts
        );
        assert_eq!(
            resolve_host_key_policy(true, None, None).unwrap(),
            HostKeyPolicy::AcceptAny
        );
        assert_eq!(
            resolve_host_key_policy(false, Some(LOWER_PIN.into()), None).unwrap(),
            HostKeyPolicy::PinnedFingerprint(VALID_PIN.into())
        );
        assert_eq!(
            resolve_host_key_policy(false, Some(MIXED_PIN.into()), None).unwrap(),
            HostKeyPolicy::PinnedFingerprint(VALID_PIN.into())
        );
        assert_eq!(
            resolve_host_key_policy(false, None, Some(PathBuf::from("/work/known_hosts"))).unwrap(),
            HostKeyPolicy::KnownHostsFile(PathBuf::from("/work/known_hosts"))
        );

        assert_eq!(
            resolve_host_key_policy(false, Some("".into()), None).unwrap_err(),
            HostKeyPolicyError::EmptyPin
        );
        for bad in ["md5:bad", "sha256:not-32-bytes", "SHA256:!!!invalid!!!"] {
            assert!(
                matches!(
                    resolve_host_key_policy(false, Some(bad.into()), None).unwrap_err(),
                    HostKeyPolicyError::InvalidPinFormat { .. }
                ),
                "expected InvalidPinFormat for {bad:?}"
            );
        }
        assert_eq!(
            resolve_host_key_policy(false, None, Some(PathBuf::new())).unwrap_err(),
            HostKeyPolicyError::EmptyKnownHosts
        );
        assert_eq!(
            resolve_host_key_policy(false, None, Some(PathBuf::from("   "))).unwrap_err(),
            HostKeyPolicyError::EmptyKnownHosts
        );
        assert!(matches!(
            resolve_host_key_policy(true, Some(VALID_PIN.into()), None).unwrap_err(),
            HostKeyPolicyError::ConflictingFlags { .. }
        ));
        assert!(matches!(
            resolve_host_key_policy(true, None, Some(PathBuf::from("/work/kh"))).unwrap_err(),
            HostKeyPolicyError::ConflictingFlags { .. }
        ));
        assert!(matches!(
            resolve_host_key_policy(false, Some(VALID_PIN.into()), Some(PathBuf::from("/work/kh"))).unwrap_err(),
            HostKeyPolicyError::ConflictingFlags { .. }
        ));

        // Malformed PinnedFingerprint fails closed as HostKeyVerificationFailed.
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("key")
            .public_key()
            .clone();
        let err = verify_host_key(
            "ember.example",
            2222,
            &HostKeyPolicy::PinnedFingerprint("SHA256:bogus".into()),
            &key,
        )
        .expect_err("malformed pin must fail closed");
        assert!(err.is_permanent());
        assert!(matches!(err, SshError::HostKeyVerificationFailed(_)), "{err:?}");
    }
}
