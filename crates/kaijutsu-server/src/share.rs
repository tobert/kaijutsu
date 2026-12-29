//! `kaijutsu-share` subsystem orchestration — server half of `/r` client shares.
//!
//! Runs a reverse-SFTP `RawSftpSession` on the server's ambient tokio runtime
//! (SFTP futures are `Send`, unlike the capnp `LocalSet`), validates `/index`
//! and registers the session with [`kaijutsu_kernel::ShareRegistry`] until close.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use kaijutsu_kernel::{SHARE_OP_TIMEOUT, ShareRegistry, ShareRow};
use kaijutsu_types::PrincipalId;
use kaijutsu_types::share::{GENERATION_EXTENSION, GENERATION_EXTENSION_VERSION, parse_manifest};

use crate::auth_db::{AuthDb, KeyRole};

/// Live `auth.db` standing check for a `kaijutsu-share` channel.
///
/// Re-checked before registration and on every keepalive tick so revocations,
/// demotions, rebinds, or dropped enrollments evict open share sessions.
#[derive(Clone)]
pub struct ShareAuth {
    auth_db: Arc<Mutex<AuthDb>>,
    fingerprint: String,
    principal: PrincipalId,
    role: KeyRole,
}

impl ShareAuth {
    pub fn new(
        auth_db: Arc<Mutex<AuthDb>>,
        fingerprint: String,
        principal: PrincipalId,
        role: KeyRole,
    ) -> Self {
        Self { auth_db, fingerprint, principal, role }
    }

    pub fn principal(&self) -> PrincipalId {
        self.principal
    }

    /// Verify that the channel's key binding is still live and permitted to
    /// hold a reverse share (`KeyRole::Unknown` requires a live enrollment).
    pub fn standing_is_current(&self) -> Result<(), String> {
        let db = self.auth_db.lock();
        let current = db
            .role_for(&self.fingerprint)
            .map_err(|e| format!("auth.db role lookup failed: {e}"))?;
        match current {
            Some((p, r)) if p == self.principal && r == self.role => {}
            Some(_) => return Err("key binding or role changed".into()),
            None => return Err("key is no longer present in auth.db".into()),
        }
        match self.role {
            KeyRole::Kaishd | KeyRole::Audio | KeyRole::Video | KeyRole::Device => {
                Err(format!("{} keys may not open kaijutsu-share", self.role.as_str()))
            }
            KeyRole::User | KeyRole::Agent => Ok(()),
            KeyRole::Unknown => match db.enrolled_owner(&self.fingerprint, self.principal) {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err("unknown-role key has no live enrollment".into()),
                Err(e) => Err(format!("auth.db enrollment lookup failed: {e}")),
            },
        }
    }
}

use russh_sftp::client::rawsession::RawSftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};

/// Cap on a client's `/index` manifest — generous for any reasonable share
/// count, small enough to bound registration memory against a hostile or
/// buggy client.
const MAX_MANIFEST_LEN: usize = 64 * 1024;

/// Keepalive ping interval (`ShareRegistry::ping`) for detecting half-open dead peers.
///
/// Must exceed [`SHARE_OP_TIMEOUT`] (10s) so a slow ping does not overlap the next
/// tick and collapse `tokio::time::interval` pacing (see test below).
pub const SHARE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Cancels `cancel` on EOF or I/O error since `RawSftpSession` exposes no close hook.
struct ClosedSignalStream<S> {
    inner: S,
    cancel: CancellationToken,
}

impl<S> ClosedSignalStream<S> {
    fn new(inner: S, cancel: CancellationToken) -> Self {
        Self { inner, cancel }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ClosedSignalStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        match &result {
            Poll::Ready(Ok(())) if buf.filled().len() == before => this.cancel.cancel(),
            Poll::Ready(Err(_)) => this.cancel.cancel(),
            _ => {}
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ClosedSignalStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Err(_)) = &result {
            this.cancel.cancel();
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Validate and register one `kaijutsu-share` channel, watch for disconnect,
/// standing loss, or keepalive failure, then unregister (logs errors instead
/// of propagating).
pub async fn run_share_session<S>(stream: S, auth: ShareAuth, registry: Arc<ShareRegistry>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_share_session_with_keepalive(stream, auth, registry, SHARE_KEEPALIVE_INTERVAL).await
}

async fn check_standing_async(auth: &ShareAuth) -> Result<(), String> {
    let auth = auth.clone();
    tokio::task::spawn_blocking(move || auth.standing_is_current())
        .await
        .map_err(|e| format!("share standing check task failed: {e}"))?
}

/// Test entry point with a configurable keepalive interval.
pub async fn run_share_session_with_keepalive<S>(
    stream: S,
    auth: ShareAuth,
    registry: Arc<ShareRegistry>,
    keepalive: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let principal = auth.principal();
    if let Err(e) = check_standing_async(&auth).await {
        log::warn!("share session for {} refused: {e}", principal.short());
        return;
    }
    let cancel = CancellationToken::new();
    let wrapped = ClosedSignalStream::new(stream, cancel.clone());
    let raw = RawSftpSession::new(wrapped);

    match register(raw, &auth, &registry).await {
        Ok((client_id, token)) => {
            log::info!(
                "share session registered: client={client_id} principal={}",
                principal.short(),
            );
            let mut tick = tokio::time::interval(keepalive);
            tick.tick().await; // first tick fires immediately; drop it
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {}
                }
                if let Err(e) = check_standing_async(&auth).await {
                    log::info!(
                        "share session for client={client_id} ({}) lost standing: {e}; closing",
                        principal.short(),
                    );
                    cancel.cancel();
                    break;
                }
                // Race ping against close signal so a mid-ping write failure evicts immediately.
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    result = registry.ping(&client_id) => {
                        if let Err(e) = result {
                            log::info!(
                                "share session for client={client_id} ({}) failed keepalive: \
                                 {e}; treating as disconnect",
                                principal.short(),
                            );
                            cancel.cancel();
                            break;
                        }
                    }
                }
            }
            registry.unregister(&client_id, token).await;
            log::info!(
                "share session for client={client_id} ({}) closed; unregistered",
                principal.short(),
            );
        }
        Err(e) => {
            log::warn!(
                "share session for {} refused: {e}",
                principal.short(),
            );
        }
    }
}

/// Validate a freshly connected client-role session and register it.
/// `raw` is consumed — on success it's moved into the registry (the whole
/// point of validating first); on any failure it's simply dropped, which
/// closes the underlying channel.
async fn register(
    raw: RawSftpSession,
    auth: &ShareAuth,
    registry: &Arc<ShareRegistry>,
) -> Result<(String, Uuid), String> {
    let principal = auth.principal();
    let version = with_timeout("init", raw.init()).await?;
    if version.extensions.get(GENERATION_EXTENSION).map(String::as_str)
        != Some(GENERATION_EXTENSION_VERSION)
    {
        return Err(format!(
            "session did not advertise {GENERATION_EXTENSION}={GENERATION_EXTENSION_VERSION} \
             — version skew, refused (crates/kaijutsu-client/src/share_server.rs \"Coherence stamp\")"
        ));
    }

    let manifest_bytes = read_whole_file(&raw, "/index").await?;
    let rows = parse_manifest(&manifest_bytes).map_err(|e| e.to_string())?;
    // `parse_manifest` already guarantees every row shares one client_id/nick
    // and the row list is non-empty.
    let client_id = rows[0].client_id.clone();
    let nick = rows[0].nick.clone();

    let mut shares = Vec::with_capacity(rows.len());
    for row in &rows {
        let path = format!("/{}", row.name);
        let attrs = with_timeout(format!("stat {path}"), raw.lstat(path.clone())).await?;
        if !attrs.attrs.is_dir() {
            return Err(format!("advertised share {path:?} is not a directory"));
        }
        shares.push(ShareRow { name: row.name.clone(), rw: row.rw });
    }

    // Re-check live standing immediately before publishing the share.
    check_standing_async(auth).await?;

    let token = registry
        .register(client_id.clone(), principal, nick, shares, raw)
        .await
        .map_err(|e| e.to_string())?;
    Ok((client_id, token))
}

/// `OPEN`/`READ`-to-`Eof`/`CLOSE` a small file, capped at
/// [`MAX_MANIFEST_LEN`] — used once per registration to fetch `/index`.
async fn read_whole_file(raw: &RawSftpSession, path: &str) -> Result<Vec<u8>, String> {
    let handle = with_timeout(
        format!("open {path}"),
        raw.open(path.to_string(), OpenFlags::READ, FileAttributes::empty()),
    )
    .await?
    .handle;

    let mut out = Vec::new();
    loop {
        if out.len() > MAX_MANIFEST_LEN {
            let _ = raw.close(handle).await;
            return Err(format!("{path} exceeds the {MAX_MANIFEST_LEN}-byte manifest cap"));
        }
        match tokio::time::timeout(SHARE_OP_TIMEOUT, raw.read(handle.as_str(), out.len() as u64, 65536))
            .await
        {
            Ok(Ok(data)) => {
                if data.data.is_empty() {
                    break;
                }
                out.extend_from_slice(&data.data);
            }
            Ok(Err(russh_sftp::client::error::Error::Status(s))) if s.status_code == StatusCode::Eof => {
                break;
            }
            Ok(Err(e)) => {
                let _ = raw.close(handle).await;
                return Err(format!("read {path}: {e}"));
            }
            Err(_) => {
                let _ = raw.close(handle).await;
                return Err(format!("read {path}: timed out"));
            }
        }
    }
    let _ = with_timeout(format!("close {path}"), raw.close(handle)).await;
    Ok(out)
}

/// Run one raw SFTP client call under [`SHARE_OP_TIMEOUT`], stringifying
/// both a timeout and a protocol error into one `Result<_, String>` — this
/// module reports failures as log lines, not typed errors, since a refused
/// registration has exactly one consumer (the log) and one outcome (the
/// channel closes).
async fn with_timeout<T, E: std::fmt::Display>(
    op: impl std::fmt::Display,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(SHARE_OP_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{op}: {e}")),
        Err(_) => Err(format!("{op}: timed out")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::{ShareArg, ShareHandler, ShareServerConfig};

    fn test_auth(principal: PrincipalId, role: KeyRole) -> (ShareAuth, Arc<Mutex<AuthDb>>, String) {
        let db = AuthDb::temporary().unwrap();
        let key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let fp = db.add_key_with_role(principal, key.public_key(), Some("share-test"), role).unwrap();
        let db = Arc::new(Mutex::new(db));
        (ShareAuth::new(db.clone(), fp.clone(), principal, role), db, fp)
    }

    #[test]
    fn keepalive_interval_outlasts_the_ping_it_paces() {
        assert!(
            SHARE_KEEPALIVE_INTERVAL > SHARE_OP_TIMEOUT,
            "SHARE_KEEPALIVE_INTERVAL ({SHARE_KEEPALIVE_INTERVAL:?}) must stay \
             above SHARE_OP_TIMEOUT ({SHARE_OP_TIMEOUT:?}) or a slow-but-alive \
             ping collapses the pacing gap between keepalive attempts"
        );
    }

    /// Wire a client-role `run_share_session` against a real
    /// `kaijutsu-client::ShareHandler` over an in-process duplex pipe — no
    /// SSH needed. Exercises the full registration handshake end to end.
    #[tokio::test]
    async fn registers_a_well_formed_client_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"hello share").unwrap();
        let args = vec![ShareArg { name: "share".to_string(), path: dir.path().to_path_buf(), rw: false }];
        let config = ShareServerConfig::new(&args, "client-xyz", "test-nick").unwrap();
        let handler = ShareHandler::new(config);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(client_io, handler).await;

        let registry = Arc::new(ShareRegistry::new());
        let principal = PrincipalId::new();
        let (auth, _db, _fp) = test_auth(principal, KeyRole::User);
        let registry_clone = registry.clone();
        let handle = tokio::spawn(run_share_session(server_io, auth, registry_clone));

        // Give the registration handshake a moment to complete, then check
        // the registry reflects it.
        for _ in 0..50 {
            if registry.is_live("client-xyz").await {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(registry.is_live("client-xyz").await, "client-xyz should be registered");
        let shares = registry.shares_of("client-xyz").await.unwrap();
        assert_eq!(shares.len(), 1);
        assert_eq!(shares[0].name, "share");

        drop(handle); // end the test without waiting for disconnect teardown
    }

    #[tokio::test]
    async fn a_session_missing_the_generation_extension_is_refused() {
        // A bare-bones handler that answers INIT without the required
        // extension — simulates version skew (an older/foreign SFTP server
        // dialed as a share by mistake).
        struct BareHandler;
        impl russh_sftp::server::Handler for BareHandler {
            type Error = russh_sftp::server::StatusReply;
            fn unimplemented(&self) -> Self::Error {
                russh_sftp::server::StatusReply::new(russh_sftp::protocol::StatusCode::OpUnsupported)
            }
        }

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(client_io, BareHandler).await;

        let registry = Arc::new(ShareRegistry::new());
        let principal = PrincipalId::system();
        let (auth, _db, _fp) = test_auth(principal, KeyRole::User);
        run_share_session(server_io, auth, registry.clone()).await;

        assert!(registry.live_clients().await.is_empty(), "an unversioned session must never register");
    }

    #[tokio::test]
    async fn unknown_role_requires_live_enrollment_and_revocation_evicts_on_keepalive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), b"hello").unwrap();

        // 1. Unenrolled Unknown key is refused before handshake.
        let agent = PrincipalId::new();
        let (auth_unenrolled, db, fp) = test_auth(agent, KeyRole::Unknown);
        assert!(auth_unenrolled.standing_is_current().is_err());

        // 2. Enrolled Unknown key is accepted and later evicted on revocation.
        let owner = PrincipalId::new();
        let owner_key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        db.lock().add_key_with_role(owner, owner_key.public_key(), Some("owner"), KeyRole::User).unwrap();
        db.lock().enroll_agent_key(&fp, owner).unwrap();
        assert!(auth_unenrolled.standing_is_current().is_ok());

        let args = vec![ShareArg { name: "share".to_string(), path: dir.path().to_path_buf(), rw: false }];
        let config = ShareServerConfig::new(&args, "enrolled-client", "agent").unwrap();
        let handler = ShareHandler::new(config);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(client_io, handler).await;

        let registry = Arc::new(ShareRegistry::new());
        let _handle = tokio::spawn(run_share_session_with_keepalive(
            server_io,
            auth_unenrolled,
            registry.clone(),
            Duration::from_millis(50),
        ));
        for _ in 0..50 {
            if registry.is_live("enrolled-client").await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(registry.is_live("enrolled-client").await);

        // Removing the key must evict the live share on the next keepalive tick.
        db.lock().remove_key(&fp).unwrap();
        for _ in 0..50 {
            if !registry.is_live("enrolled-client").await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !registry.is_live("enrolled-client").await,
            "S4: revoked share key stayed registered past keepalive"
        );
    }
}
