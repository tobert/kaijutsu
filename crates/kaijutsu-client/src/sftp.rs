//! SFTP transport and content-addressed object resolution over SSH.
//!
//! [`SftpClient`] binds a dedicated SSH connection to the `sftp` subsystem;
//! [`CasResolver`] layers a local XDG CAS cache over `/v/cas/<hash>`.
//! SFTP futures are `Send`, independent of the RPC actor's `spawn_local` thread.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use russh_sftp::client::SftpSession;
use tokio::sync::Mutex as AsyncMutex;

use kaijutsu_cas::{CasConfig, ContentHash, ContentStore, FileStore, StoreError};
use kaijutsu_types::SSH_SFTP_SUBSYSTEM;

use crate::ssh::{SshClient, SshConfig, SshError};

/// Map a `russh_sftp` client error into our typed error, preserving the
/// no-such-file distinction (a genuinely-absent path) apart from opaque
/// transport/protocol failures.
fn map_sftp_err(e: russh_sftp::client::error::Error) -> SftpError {
    use russh_sftp::client::error::Error as E;
    use russh_sftp::protocol::StatusCode;
    match e {
        E::Status(s) if s.status_code == StatusCode::NoSuchFile => {
            SftpError::NotFound(s.error_message)
        }
        other => SftpError::Protocol(other.to_string()),
    }
}

/// Failures along the fetch path: the SSH transport, the SFTP protocol, an
/// object that failed its self-verification, or the local cache store.
#[derive(Debug, thiserror::Error)]
pub enum SftpError {
    #[error("SSH transport: {0}")]
    Ssh(#[from] SshError),

    #[error("SFTP protocol: {0}")]
    Protocol(String),

    /// The path does not exist on the server (SFTP `SSH_FX_NO_SUCH_FILE`). A
    /// distinct variant so a caller can tell a genuinely-absent object from a
    /// transport failure: `/v/cas/<hash>` not yet replicated is a normal,
    /// non-retryable "404", whereas a dropped connection mid-fetch is worth a
    /// retry. Flattening both into an opaque string would erase that.
    #[error("no such path: {0}")]
    NotFound(String),

    /// Fetched bytes did not hash back to the requested address. The CAS is
    /// self-verifying: a corrupt or substituted object crashes the resolve
    /// rather than caching a lie.
    #[error(
        "object {expected} failed verification: fetched bytes hash to {got} \
         (corrupt or wrong object)"
    )]
    HashMismatch {
        expected: ContentHash,
        got: ContentHash,
    },

    #[error("local CAS cache: {0}")]
    Cache(#[from] StoreError),
}

/// A live SFTP session over the kaijutsu SSH transport.
///
/// Holds its own [`SshClient`] because the underlying SSH session must outlive
/// the channel the SFTP session wraps — dropping the client closes the
/// connection out from under the stream.
pub struct SftpClient {
    // Field order is load-bearing. Rust drops fields in *declaration* order, so
    // `session` (declared first) drops — and cleanly closes its channel —
    // BEFORE `_ssh` tears down the SSH connection underneath it. Reversed, the
    // connection would die first and the session's close would race a dead
    // transport. `_ssh` is otherwise unused after connect: it just keeps the
    // connection alive for the session's lifetime.
    session: SftpSession,
    _ssh: SshClient,
}

impl SftpClient {
    /// Canonical VFS path `/v/cas/<ab>/<full-hash>` (256-way prefix sharded; BLAKE3 is uniform).
    pub fn object_path(hash: &ContentHash) -> String {
        format!("{}/{}/{}", kaijutsu_types::paths::CAS_ROOT, hash.prefix(), hash)
    }

    /// Open an SSH connection, authenticate, and bind a channel to the `sftp`
    /// subsystem, returning a ready session.
    ///
    /// Opens its **own** connection (full TCP + auth), not a channel multiplexed
    /// onto an existing one — see the module docs for why, and the future
    /// optimization.
    ///
    /// Logs INFO on success — the happy-path counterpart to the redial
    /// warning `CasResolver`'s callers log on a stale transport, so a slow
    /// or repeated (re)connect is visible without enabling debug logging.
    pub async fn connect(config: SshConfig) -> Result<Self, SftpError> {
        let started = std::time::Instant::now();
        let mut ssh = SshClient::new(config);
        let channel = ssh.connect_subsystem(SSH_SFTP_SUBSYSTEM).await?;
        let session = SftpSession::new(channel.into_stream())
            .await
            .map_err(map_sftp_err)?;
        tracing::info!("sftp session ready in {}ms", started.elapsed().as_millis());
        Ok(Self { session, _ssh: ssh })
    }

    /// Read an entire VFS path into memory over SFTP (`NotFound` on missing path).
    pub async fn read(&self, path: &str) -> Result<Vec<u8>, SftpError> {
        self.session.read(path).await.map_err(map_sftp_err)
    }

    /// Read an object from `/v/cas/<hash>` (unverified — [`CasResolver`] does
    /// the verification before it trusts the bytes).
    pub async fn read_object(&self, hash: &ContentHash) -> Result<Vec<u8>, SftpError> {
        self.read(&Self::object_path(hash)).await
    }
}

/// Something that can fetch object bytes by hash. [`SftpClient`] is the production
/// implementor; tests supply a stub so the [`CasResolver`] cache/verify logic
/// is exercised without a live server.
#[async_trait]
pub trait CasFetch: Send + Sync {
    async fn fetch(&self, hash: &ContentHash) -> Result<Vec<u8>, SftpError>;
}

#[async_trait]
impl CasFetch for SftpClient {
    async fn fetch(&self, hash: &ContentHash) -> Result<Vec<u8>, SftpError> {
        self.read_object(hash).await
    }
}

/// Whether [`CasResolver::resolve`] hit local cache (or coalesced onto a sibling's
/// fetch) versus performing a wire fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveSource {
    Hit,
    Fetched,
}

impl ResolveSource {
    /// A short label for a log line — `"cache hit"` / `"fetched"`.
    pub fn label(self) -> &'static str {
        match self {
            ResolveSource::Hit => "cache hit",
            ResolveSource::Fetched => "fetched",
        }
    }
}

/// Resolves content-addressed objects through a local XDG CAS cache, fetching
/// misses over the wire and re-verifying before it trusts (and caches) them.
///
/// - **hit** → local bytes, no wire traffic ([`ResolveSource::Hit`]).
/// - **miss** → fetch → verify the fetched bytes hash back to the requested
///   address → store → return ([`ResolveSource::Fetched`]). A mismatch is
///   [`SftpError::HashMismatch`]; the bad bytes are never cached.
pub struct CasResolver<F: CasFetch> {
    cache: CasCache,
    fetch: F,
}

/// Local CAS resolution shared by SFTP and connection-local RPC fetches.
/// The fetch future is polled only on a miss, under the per-hash lock.
pub struct CasCache {
    store: FileStore,
    max_bytes: Option<usize>,
    /// Per-hash fetch locks — the single-flight gate. Concurrent misses for one
    /// hash serialize on the hash's `AsyncMutex`, so only the first crosses the
    /// wire; the rest wake to a cache hit (the double-check inside the lock). A
    /// vamp repeating one clip must not open N transfers. The map is keyed by
    /// hash and self-prunes: the last holder out of a hash's lock drops its
    /// entry (all clones happen under this std `Mutex`, so the strong-count
    /// check is race-free).
    locks: Mutex<HashMap<ContentHash, Arc<AsyncMutex<()>>>>,
}

/// Prunes a single-flight lock-map entry when a resolve's hold on the hash's
/// lock ends — on return, on a cancelled task dropped mid-await, or on a panic
/// in the fetch. Race-free because every clone of the lock `Arc` happens under
/// the same std `Mutex` this guard takes: `strong_count <= 2` (the map entry +
/// this guard's clone) means no other resolve still holds the lock, so removing
/// it is safe; a queued waiter keeps a third clone, so the last one out prunes.
struct FlightGuard<'a> {
    locks: &'a Mutex<HashMap<ContentHash, Arc<AsyncMutex<()>>>>,
    hash: ContentHash,
    lock: Arc<AsyncMutex<()>>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        // A Drop must not panic (a double-panic aborts); the std `Mutex` here is
        // only ever held for these O(1) map ops and never across user code, so
        // it can't actually be poisoned — but tolerate it defensively.
        if let Ok(mut locks) = self.locks.lock()
            && Arc::strong_count(&self.lock) <= 2
        {
            locks.remove(&self.hash);
        }
    }
}

impl<F: CasFetch> CasResolver<F> {
    /// Build a resolver over an explicit cache directory (tests, custom roots).
    pub fn new(cache: FileStore, fetch: F) -> Self {
        Self {
            cache: CasCache { store: cache, max_bytes: None, locks: Mutex::new(HashMap::new()) },
            fetch,
        }
    }

    /// Build a resolver whose cache is the per-user XDG CAS cache
    /// (`$XDG_CACHE_HOME/kaijutsu/cas`).
    ///
    /// Metadata sidecars are **off**: the cache keys on the content hash and the
    /// mime is never read back here (the clip carries the real one), so a
    /// per-object `.json` would just double the inode count — and `FileStore`'s
    /// metadata is first-writer-wins, which would pin our placeholder mime.
    pub fn with_xdg_cache(fetch: F) -> Self {
        let config = CasConfig {
            base_path: default_cache_dir(),
            store_metadata: false,
            read_only: false,
        };
        Self::new(FileStore::new(config), fetch)
    }

    /// Resolve an object to its bytes, fetching and caching on a miss (single-flight per hash).
    pub async fn resolve(&self, hash: &ContentHash) -> Result<(Vec<u8>, ResolveSource), SftpError> {
        self.cache.resolve(hash, self.fetch.fetch(hash)).await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CasCacheError {
    #[error("local CAS cache: {0}")]
    Store(#[from] StoreError),
    #[error("object {expected} failed verification: bytes hash to {got} (corrupt or wrong object)")]
    HashMismatch { expected: ContentHash, got: ContentHash },
    #[error("object exceeds the {max_bytes}-byte CAS cache limit")]
    TooLarge { max_bytes: usize },
}

impl From<CasCacheError> for SftpError {
    fn from(err: CasCacheError) -> Self {
        match err {
            CasCacheError::Store(err) => Self::Cache(err),
            CasCacheError::HashMismatch { expected, got } => Self::HashMismatch { expected, got },
            other => Self::Protocol(other.to_string()),
        }
    }
}

impl CasCache {
    /// Keep whole-object allocation bounded and verify hits as well as fetched bytes.
    pub fn bounded(store: FileStore, max_bytes: usize) -> Self {
        Self { store, max_bytes: Some(max_bytes), locks: Mutex::new(HashMap::new()) }
    }

    /// Read a verified cached object, or resolve a miss with the supplied future.
    /// The caller must also bound allocations within the fetch itself.
    pub async fn resolve<E: From<CasCacheError>>(
        &self,
        hash: &ContentHash,
        fetch: impl Future<Output = Result<Vec<u8>, E>>,
    ) -> Result<(Vec<u8>, ResolveSource), E> {
        // Fast path: a cache hit needs no lock and no wire.
        if let Some(bytes) = self.retrieve(hash)? {
            return Ok((bytes, ResolveSource::Hit));
        }

        // Single-flight: take (or create) this hash's fetch lock. All clones
        // happen while holding the std `Mutex`, so the strong-count prune in the
        // guard is race-free.
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            locks
                .entry(hash.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        // The guard prunes the map entry on *every* exit — normal return, a
        // cancelled task dropped mid-await, or a panic in the fetch — so a
        // coalescing lock can never leak. It is declared before `_guard` so on
        // scope exit `_guard` (the async lock) releases first, then the prune
        // runs.
        let flight = FlightGuard {
            locks: &self.locks,
            hash: hash.clone(),
            lock,
        };
        let _guard = flight.lock.lock().await;
        // Double-check: whoever held the lock before us may have cached it.
        if let Some(bytes) = self.retrieve(hash)? {
            return Ok((bytes, ResolveSource::Hit));
        }

        let bytes = fetch.await?;
        if let Some(max_bytes) = self.max_bytes
            && bytes.len() > max_bytes
        {
            return Err(CasCacheError::TooLarge { max_bytes }.into());
        }
        verify_object(hash, &bytes)?;

        // This layer does not know the media type. The cache keys on the hash.
        self.store.store(&bytes, "application/octet-stream").map_err(CasCacheError::from)?;
        Ok((bytes, ResolveSource::Fetched))
    }

    fn retrieve(&self, hash: &ContentHash) -> Result<Option<Vec<u8>>, CasCacheError> {
        let Some(max_bytes) = self.max_bytes else { return Ok(self.store.retrieve(hash)?); };
        let Some(path) = self.store.path(hash) else { return Ok(None); };
        use std::io::{ErrorKind, Read};
        let io_error = |source| StoreError::ReadObject { path: path.clone(), source };
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(err).into()),
        };
        let len = file.metadata().map_err(io_error)?.len();
        if len > max_bytes as u64 {
            return Err(CasCacheError::TooLarge { max_bytes });
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len as usize).map_err(|err| io_error(std::io::Error::other(err)))?;
        bytes.resize(len as usize, 0);
        file.read_exact(&mut bytes).map_err(io_error)?;
        // Check for growth since metadata without allocating beyond the limit.
        match file.read_exact(&mut [0]) {
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => (),
            Err(err) => return Err(io_error(err).into()),
            Ok(()) => return Err(io_error(std::io::Error::other("cached object grew during read")).into()),
        }
        verify_object(hash, &bytes)?;
        Ok(Some(bytes))
    }
}

fn verify_object(hash: &ContentHash, bytes: &[u8]) -> Result<(), CasCacheError> {
    let got = ContentHash::from_data(bytes);
    if got != *hash {
        return Err(CasCacheError::HashMismatch { expected: hash.clone(), got });
    }
    Ok(())
}

/// `$XDG_CACHE_HOME/kaijutsu/cas`, falling back to `./.cache/kaijutsu/cas` if unavailable.
pub fn default_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("kaijutsu")
        .join("cas")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    /// A fetch stub that returns fixed bytes and counts calls, so the resolver's
    /// cache/verify logic is testable without a server.
    struct StubFetch {
        body: Vec<u8>,
        calls: Mutex<usize>,
    }

    impl StubFetch {
        fn new(body: impl Into<Vec<u8>>) -> Self {
            Self {
                body: body.into(),
                calls: Mutex::new(0),
            }
        }
        fn call_count(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    #[async_trait]
    impl CasFetch for StubFetch {
        async fn fetch(&self, _hash: &ContentHash) -> Result<Vec<u8>, SftpError> {
            *self.calls.lock().unwrap() += 1;
            Ok(self.body.clone())
        }
    }

    #[test]
    fn object_path_is_sharded_on_leading_two_hex() {
        let h = ContentHash::from_data(b"whatever");
        assert_eq!(
            SftpClient::object_path(&h),
            format!("{}/{}/{}", kaijutsu_types::paths::CAS_ROOT, h.prefix(), h)
        );
        // The shard is the leaf hash's own prefix — the server maps it back.
        assert!(SftpClient::object_path(&h).starts_with(&format!(
            "{}/{}/",
            kaijutsu_types::paths::CAS_ROOT,
            h.prefix()
        )));
    }

    #[tokio::test]
    async fn a_miss_fetches_verifies_and_caches() {
        let dir = TempDir::new().unwrap();
        let body = b"clip bytes".to_vec();
        let hash = ContentHash::from_data(&body);
        let resolver = CasResolver::new(FileStore::at_path(dir.path()), StubFetch::new(body.clone()));

        let (got, source) = resolver.resolve(&hash).await.unwrap();
        assert_eq!(got, body, "returns the fetched bytes");
        assert_eq!(source, ResolveSource::Fetched, "a genuine miss reports Fetched");
        assert_eq!(resolver.fetch.call_count(), 1, "fetched once");
        assert!(resolver.cache.store.exists(&hash), "cached the verified object");
    }

    #[tokio::test]
    async fn a_second_resolve_is_a_cache_hit() {
        let dir = TempDir::new().unwrap();
        let body = b"cache me once".to_vec();
        let hash = ContentHash::from_data(&body);
        let resolver = CasResolver::new(FileStore::at_path(dir.path()), StubFetch::new(body.clone()));

        resolver.resolve(&hash).await.unwrap(); // miss → fetch + cache
        let (got, source) = resolver.resolve(&hash).await.unwrap(); // hit
        assert_eq!(got, body);
        assert_eq!(source, ResolveSource::Hit, "the second resolve is a cache hit");
        assert_eq!(resolver.fetch.call_count(), 1, "the second resolve did not fetch");
    }

    #[tokio::test]
    async fn a_prewarmed_cache_never_fetches() {
        let dir = TempDir::new().unwrap();
        let body = b"already local".to_vec();
        let cache = FileStore::at_path(dir.path());
        let hash = cache.store(&body, "application/octet-stream").unwrap();

        // Stub would return junk — proving the resolver serves the cache, not it.
        let resolver = CasResolver::new(cache, StubFetch::new(vec![0xde, 0xad]));
        let (got, source) = resolver.resolve(&hash).await.unwrap();
        assert_eq!(got, body);
        assert_eq!(source, ResolveSource::Hit, "a prewarmed cache is always a hit");
        assert_eq!(resolver.fetch.call_count(), 0, "cache hit skips the wire");
    }

    /// A fetch stub that sleeps (so concurrent resolves genuinely overlap) and
    /// counts calls across threads.
    struct SlowStub {
        body: Vec<u8>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl CasFetch for SlowStub {
        async fn fetch(&self, _hash: &ContentHash) -> Result<Vec<u8>, SftpError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(self.body.clone())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_resolves_of_one_hash_coalesce_to_one_fetch() {
        let dir = TempDir::new().unwrap();
        let body = b"repeated clip in a vamp".to_vec();
        let hash = ContentHash::from_data(&body);
        let resolver = Arc::new(CasResolver::new(
            FileStore::at_path(dir.path()),
            SlowStub {
                body: body.clone(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            },
        ));

        // Fire eight concurrent resolves for the SAME hash; the slow fetch means
        // they all reach the per-hash lock before the first completes.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let r = resolver.clone();
                let h = hash.clone();
                tokio::spawn(async move { r.resolve(&h).await })
            })
            .collect();

        for handle in handles {
            let (got, _source) = handle.await.unwrap().unwrap();
            assert_eq!(got, body, "every resolver gets the bytes");
        }

        assert_eq!(
            resolver.fetch.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "single-flight: concurrent misses coalesce onto one wire transfer"
        );
        // The lock map self-pruned after the flight settled.
        assert!(
            resolver.cache.locks.lock().unwrap().is_empty(),
            "per-hash lock entry must be reclaimed once the flight completes"
        );
    }

    /// A panic in the fetch must not leak the single-flight lock entry — the
    /// RAII `FlightGuard` prunes it on unwind, so a later resolve of the same
    /// hash doesn't find a stale lock (and the map doesn't grow forever).
    #[tokio::test]
    async fn a_panicking_fetch_does_not_leak_the_flight_lock() {
        struct PanicFetch;
        #[async_trait]
        impl CasFetch for PanicFetch {
            async fn fetch(&self, _hash: &ContentHash) -> Result<Vec<u8>, SftpError> {
                panic!("fetch blew up");
            }
        }

        let dir = TempDir::new().unwrap();
        let hash = ContentHash::from_data(b"will panic on fetch");
        let resolver = Arc::new(CasResolver::new(FileStore::at_path(dir.path()), PanicFetch));

        // Run on a task so the panic surfaces as a JoinError, not a test abort.
        let r = resolver.clone();
        let h = hash.clone();
        let joined = tokio::spawn(async move { r.resolve(&h).await }).await;
        assert!(joined.is_err(), "the panicking fetch should surface as a JoinError");

        assert!(
            resolver.cache.locks.lock().unwrap().is_empty(),
            "the single-flight lock entry must be pruned even when the fetch panics"
        );
    }

    #[tokio::test]
    async fn bounded_cas_cache_refuses_oversize_and_corrupt_hits() {
        let dir = TempDir::new().unwrap();
        let store = FileStore::at_path(dir.path());
        let valid = store.store(b"good", "application/octet-stream").unwrap();
        let oversize = store.store(b"excess", "application/octet-stream").unwrap();
        let path = store.path(&valid).unwrap();
        let cache = CasCache::bounded(store, 4);

        let (bytes, source) = cache.resolve::<CasCacheError>(&valid, async { panic!("verified hit must not fetch") }).await.unwrap();
        assert_eq!(bytes, b"good");
        assert_eq!(source, ResolveSource::Hit);
        let error = cache.resolve::<CasCacheError>(&oversize, async { panic!("oversize hit must not fetch") }).await.unwrap_err();
        assert!(matches!(error, CasCacheError::TooLarge { max_bytes: 4 }));

        std::fs::write(path, b"evil").unwrap();
        let error = cache.resolve::<CasCacheError>(&valid, async { panic!("corrupt hit must not fetch") }).await.unwrap_err();
        assert!(matches!(error, CasCacheError::HashMismatch { .. }));
    }

    #[tokio::test]
    async fn a_hash_mismatch_fails_loud_and_caches_nothing() {
        let dir = TempDir::new().unwrap();
        // Ask for the hash of the real object, but the fetch returns an impostor.
        let wanted = ContentHash::from_data(b"the real object");
        let resolver =
            CasResolver::new(FileStore::at_path(dir.path()), StubFetch::new(b"an impostor".to_vec()));

        let err = resolver.resolve(&wanted).await.unwrap_err();
        assert!(matches!(err, SftpError::HashMismatch { .. }), "got {err:?}");
        assert!(
            resolver.cache.retrieve(&wanted).unwrap().is_none(),
            "corrupt bytes must never enter the cache"
        );
    }
}
