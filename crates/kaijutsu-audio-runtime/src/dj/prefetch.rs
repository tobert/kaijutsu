//! Resolve CAS media on a dedicated audio RPC connection, off the DJ loop.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kaijutsu_cas::{CasConfig, ContentHash, FileStore};
use kaijutsu_client::audio_rpc::{MAX_AUDIO_CAS_CHUNK_BYTES, is_audio_rpc_disconnected};
use kaijutsu_client::sftp::{CasCache, CasCacheError};
use kaijutsu_client::{AudioActorHandle, AudioClient, AudioHandle, ConnectError, KeySource, RpcError, SshConfig, SshError};
use kaijutsu_types::{KernelId, PrincipalId};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

/// What a [`PrefetchOutcome`] represents once its CAS fetch completes.
pub(crate) enum PrefetchKind {
    Audio { deadline: Instant, stamped: bool },
    /// `CLIP_MIME` JSON record; parsed then followed by a `ClipMedia` fetch.
    ClipRecord { deadline: Instant, stamped: bool },
    ClipMedia {
        deadline: Instant,
        stamped: bool,
        src_offset: Option<Duration>,
        src_len: Option<Duration>,
        gain_db: f64,
    },
    /// Cache-warm (`PREPARE_MIME`); never plays, only warms the XDG CAS cache.
    Warm { started: Instant },
}

/// Resolved (or failed) CAS prefetch sent back to the DJ `select!` loop.
pub(crate) struct PrefetchOutcome {
    pub(crate) mime: String,
    pub(crate) hash: ContentHash,
    pub(crate) kind: PrefetchKind,
    pub(crate) result: Result<Vec<u8>, String>,
    pub(crate) generation: u64,
}

const REQUESTS: usize = 16;
const OUTCOMES: usize = 2;
const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const JOB_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
struct Scope {
    generation: u64,
    actor: Option<AudioActorHandle>,
    kernel: Option<KernelId>,
}

struct Request {
    generation: u64,
    expires: Instant,
    config: SshConfig,
    hash: ContentHash,
    mime: String,
    kind: PrefetchKind,
    #[cfg(test)]
    test_completion: Option<mpsc::Sender<ContentHash>>,
}

/// One worker owns the !Send RPC handles and performs cache I/O. There is at
/// most one resolve in flight; repeated successful misses become cache hits.
pub(crate) struct CasPrefetch {
    requests: mpsc::Sender<Request>,
    scope: watch::Sender<Scope>,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl CasPrefetch {
    pub(crate) fn new() -> (Self, mpsc::Receiver<PrefetchOutcome>) {
        Self::at_cache_root(kaijutsu_client::default_cache_dir().with_file_name("audio-cas"))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_test_cache(root: PathBuf) -> (Self, mpsc::Receiver<PrefetchOutcome>) {
        Self::at_cache_root(root)
    }

    fn at_cache_root(root: PathBuf) -> (Self, mpsc::Receiver<PrefetchOutcome>) {
        let (requests, jobs) = mpsc::channel(REQUESTS);
        let (tx, rx) = mpsc::channel(OUTCOMES);
        let (scope, scopes) = watch::channel(Scope::default());
        let (stop, stopped) = oneshot::channel();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()
            .expect("cas-prefetch tokio runtime");
        let join = std::thread::Builder::new().name("kaijutsu-cas-prefetch".into()).spawn(move || {
            rt.block_on(async {
                let local = tokio::task::LocalSet::new();
                local.run_until(run_worker(root, scopes, jobs, tx, stopped)).await;
            });
        }).expect("cas-prefetch worker");
        (Self { requests, scope, stop: Some(stop), join: Some(join) }, rx)
    }

    pub(crate) fn reset_scope(&self, actor: Option<AudioActorHandle>, kernel: Option<KernelId>) {
        self.scope.send_modify(|scope| {
            *scope = Scope { generation: scope.generation.wrapping_add(1), actor, kernel };
        });
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.scope.borrow().generation == generation
    }

    /// Submit without waiting for the worker, connection, or disk.
    pub(crate) fn dispatch(&self, hash: ContentHash, mime: String, config: SshConfig, kind: PrefetchKind) {
        let request = Request {
            generation: self.scope.borrow().generation,
            expires: Instant::now() + JOB_TIMEOUT,
            config, hash, mime, kind,
            #[cfg(test)]
            test_completion: None,
        };
        if let Err(err) = self.requests.try_send(request) {
            match err {
                mpsc::error::TrySendError::Full(job) => warn!(hash = %job.hash, "CAS prefetch queue full; dropped cue"),
                mpsc::error::TrySendError::Closed(job) => warn!(hash = %job.hash, "CAS prefetch worker stopped; dropped cue"),
            }
        }
    }
}

impl Drop for CasPrefetch {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() { let _ = stop.send(()); }
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            warn!("CAS prefetch worker panicked");
        }
    }
}

async fn run_worker(
    root: PathBuf,
    mut scopes: watch::Receiver<Scope>,
    mut jobs: mpsc::Receiver<Request>,
    tx: mpsc::Sender<PrefetchOutcome>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut session = None;
    let mut session_generation = 0;
    loop {
        let job = tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = tx.closed() => break,
            _ = scopes.changed() => { session = None; continue; }
            job = jobs.recv() => match job { Some(job) => job, None => break },
        };
        let scope = scopes.borrow_and_update().clone();
        if session_generation != scope.generation {
            session = None;
            session_generation = scope.generation;
        }
        if job.generation != scope.generation { continue; }
        let result = tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = tx.closed() => break,
            _ = scopes.changed() => { session = None; continue; }
            result = resolve_request(&root, &scope, &job, &mut session) => result,
        };
        let outcome = PrefetchOutcome {
            generation: job.generation,
            hash: job.hash,
            mime: job.mime,
            kind: job.kind,
            result: result.map_err(|err| err.message),
        };
        // Keep at most this one completed object outside the bounded queue.
        // Backpressure parks the worker, never the DJ. Stop or a replacement
        // scope can discard an obsolete outcome even while the queue is full.
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = scopes.changed() => { session = None; }
            sent = tx.send(outcome) => if sent.is_err() { break; },
        }
    }
}

#[derive(Debug)]
struct ResolveError {
    message: String,
    redial: bool,
}

impl ResolveError {
    fn object(message: impl Into<String>) -> Self {
        Self { message: message.into(), redial: false }
    }

    fn transport(message: impl Into<String>) -> Self {
        Self { message: message.into(), redial: true }
    }
}

impl From<RpcError> for ResolveError {
    fn from(err: RpcError) -> Self {
        Self { redial: is_audio_rpc_disconnected(&err), message: err.to_string() }
    }
}

impl From<ConnectError> for ResolveError {
    fn from(err: ConnectError) -> Self {
        match err {
            ConnectError::Rpc(err) => err.into(),
            other => Self {
                redial: matches!(&other, ConnectError::Ssh(SshError::ConnectionFailed(_) | SshError::Disconnected) | ConnectError::Io(_)),
                message: other.to_string(),
            },
        }
    }
}

impl From<CasCacheError> for ResolveError {
    fn from(err: CasCacheError) -> Self { Self::object(err.to_string()) }
}

async fn resolve_request(
    root: &Path, scope: &Scope, job: &Request, session: &mut Option<Session>,
) -> Result<Vec<u8>, ResolveError> {
    #[cfg(test)]
    if let Some(completed) = &job.test_completion {
        completed.try_send(job.hash.clone()).expect("fixture completion channel has room");
        return Ok(job.hash.as_str().as_bytes().to_vec());
    }
    for attempt in 0..=1 {
        let started = Instant::now();
        if started >= job.expires {
            return Err(ResolveError::object("CAS prefetch expired in queue or before redial"));
        }
        let deadline = (started + FETCH_TIMEOUT).min(job.expires);
        let result = tokio::time::timeout_at(deadline.into(), resolve_once(root, scope, job, session)).await
            .unwrap_or_else(|_| Err(ResolveError::transport("CAS prefetch timed out")));
        match result {
            Ok((bytes, source)) => {
                if Instant::now() >= job.expires {
                    return Err(ResolveError::object("CAS prefetch completed after its time budget"));
                }
                info!("media resolved ({}) {} bytes in {}ms", source.label(), bytes.len(), started.elapsed().as_millis());
                return Ok(bytes);
            }
            Err(err) => {
                if err.redial { *session = None; }
                if !err.redial || attempt == 1 || Instant::now() >= job.expires { return Err(err); }
                debug!(error = %err.message, "audio CAS transport lost; redialing once");
            }
        }
    }
    unreachable!("each prefetch has at most two attempts")
}

struct Session {
    config: SshConfig,
    cache: CasCache,
    handle: AudioHandle,
    client: AudioClient,
}

impl Drop for Session {
    fn drop(&mut self) { self.client.abort(); }
}

async fn resolve_once(
    root: &Path, scope: &Scope, job: &Request, session: &mut Option<Session>,
) -> Result<(Vec<u8>, kaijutsu_client::ResolveSource), ResolveError> {
    if session.as_ref().is_some_and(|s| !same_dial_config(&s.config, &job.config)) {
        *session = None;
    }
    if session.is_none() {
        // This is a separate transport: agent selection or a replaced key file
        // can authenticate as a different rig even with the same dial settings.
        let expected_principal = match &scope.actor {
            Some(actor) => Some(actor.whoami().await.map_err(|err| {
                ResolveError::object(format!("cannot confirm audio subscription identity: {err}"))
            })?.principal_id),
            None => None,
        };
        let client = kaijutsu_client::connect_ssh_audio(job.config.clone()).await?;
        let (handle, kernel) = client.bind_audio().await?;
        let principal = client.whoami().await?.principal_id;
        if scope.kernel.is_some_and(|expected| expected != kernel)
            || expected_principal.is_some_and(|expected| expected != principal)
        {
            return Err(ResolveError::object("CAS connection does not match the audio subscription identity"));
        }
        let cache = CasCache::bounded(FileStore::new(CasConfig {
            base_path: scoped_cache(root, &job.config, kernel, principal),
            store_metadata: false,
            read_only: false,
        }), MAX_OBJECT_BYTES);
        *session = Some(Session { config: job.config.clone(), cache, handle, client });
    }
    let session = session.as_ref().expect("CAS connection established");
    // Already cached bytes stay local and do not recheck server grants on a
    // hit. A replacement identity can only address its own cache namespace.
    session.cache.resolve(&job.hash, fetch_object(&session.handle, &job.hash)).await
}

fn scoped_cache(root: &Path, config: &SshConfig, kernel: KernelId, principal: PrincipalId) -> PathBuf {
    let endpoint = ContentHash::from_data(format!("{}\0{}", config.host, config.port).as_bytes());
    root.join(endpoint.as_str()).join(kernel.to_hex()).join(principal.to_hex())
}

fn same_dial_config(a: &SshConfig, b: &SshConfig) -> bool {
    a.host == b.host && a.port == b.port && a.username == b.username && a.host_key_policy == b.host_key_policy
        && match (&a.key_source, &b.key_source) {
            (KeySource::Agent, KeySource::Agent) => true,
            (KeySource::AgentKey { fingerprint: a }, KeySource::AgentKey { fingerprint: b }) => a == b,
            (KeySource::File { path: a, passphrase: ap }, KeySource::File { path: b, passphrase: bp }) => a == b && ap == bp,
            (KeySource::InMemory(a), KeySource::InMemory(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => false,
        }
}

async fn fetch_object(handle: &AudioHandle, hash: &ContentHash) -> Result<Vec<u8>, ResolveError> {
    let reader = handle.open_cas(hash).await?;
    let len = reader.len();
    let mut bytes = object_buffer(len)?;
    while (bytes.len() as u64) < len {
        let offset = bytes.len() as u64;
        let want = (len - offset).min(u64::from(MAX_AUDIO_CAS_CHUNK_BYTES)) as u32;
        let chunk = reader.read(offset, want).await?;
        if chunk.len() != want as usize {
            return Err(ResolveError::object(format!("CAS returned {} bytes at offset {offset}; expected {want}", chunk.len())));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn object_buffer(len: u64) -> Result<Vec<u8>, ResolveError> {
    if len > MAX_OBJECT_BYTES as u64 {
        return Err(CasCacheError::TooLarge { max_bytes: MAX_OBJECT_BYTES }.into());
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len as usize)
        .map_err(|err| ResolveError::object(format!("cannot allocate CAS object ({len} bytes): {err}")))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_client::{HostKeyPolicy, ResolveSource};
    use kaijutsu_types::VfsErrorKind;

    enum BurstEnd { Drain, Stop, Reset }

    async fn completed_burst(end: BurstEnd) {
        tokio::time::timeout(Duration::from_secs(5), tokio::task::LocalSet::new().run_until(async {
            let (requests, jobs) = mpsc::channel(REQUESTS);
            let (tx, mut rx) = mpsc::channel(OUTCOMES);
            let (scope, scopes) = watch::channel(Scope::default());
            let (stop, stopped) = oneshot::channel();
            let (finished, mut completions) = mpsc::channel(3);
            let fixture = SshConfig {
                host: "media.example.ts.net".into(), port: 2222, username: "fixture".into(),
                key_source: KeySource::Agent, host_key_policy: HostKeyPolicy::AcceptAny,
            };
            let request = |hash, generation| Request {
                config: fixture.clone(),
                generation,
                expires: Instant::now() + JOB_TIMEOUT,
                hash,
                mime: "audio/wav".into(),
                kind: PrefetchKind::Warm { started: Instant::now() },
                test_completion: Some(finished.clone()),
            };
            let mut expected: Vec<_> = (0u8..3).map(|n| ContentHash::from_data(&[n])).collect();
            for hash in &expected {
                assert!(requests.try_send(request(hash.clone(), 0)).is_ok(), "all three jobs must enter the bounded queue");
            }
            let after_reset = matches!(end, BurstEnd::Reset).then(|| request(ContentHash::from_data(&[3]), 1));
            drop(finished);
            // Close the input for the drain case so a missing outcome is a
            // count mismatch, not a timeout.
            let keep_requests_open = (!matches!(end, BurstEnd::Drain)).then_some(requests);
            let worker = tokio::task::spawn_local(run_worker(PathBuf::new(), scopes, jobs, tx, stopped));
            // The worker and this drain run on the same thread. Once the last
            // completion is reported, the worker gets to its send before we
            // can free an outcome slot. No scheduler delay is assumed.
            for hash in &expected {
                assert_eq!(completions.recv().await.as_ref(), Some(hash));
            }
            assert_eq!(rx.len(), OUTCOMES, "the DJ has not freed any outcome slot");
            if matches!(end, BurstEnd::Stop) {
                stop.send(()).unwrap();
                worker.await.unwrap();
                assert_eq!(rx.len(), OUTCOMES, "shutdown must not require consuming queued outcomes");
            } else {
                if let Some(replacement) = after_reset {
                    scope.send_modify(|scope| scope.generation = 1);
                    expected[2] = replacement.hash.clone();
                    let requests = keep_requests_open.unwrap();
                    assert!(requests.try_send(replacement).is_ok());
                    drop(requests);
                    assert_eq!(completions.recv().await.as_ref(), expected.last(),
                        "replacement scope must make progress without draining the old queue");
                }
                let mut delivered = Vec::new();
                while let Some(outcome) = rx.recv().await {
                    assert_eq!(outcome.result.unwrap(), outcome.hash.as_str().as_bytes());
                    delivered.push(outcome.hash);
                }
                worker.await.unwrap();
                assert_eq!(delivered, expected, "all accepted completions must reach the DJ in order");
            }
        })).await.expect("prefetch worker did not finish");
    }

    #[tokio::test]
    async fn completed_burst_survives_slow_outcome_drain() {
        completed_burst(BurstEnd::Drain).await;
    }

    #[tokio::test]
    async fn stopping_with_full_outcome_queue_does_not_require_drain() {
        completed_burst(BurstEnd::Stop).await;
    }

    #[tokio::test]
    async fn resetting_scope_with_full_outcome_queue_cancels_waiting_delivery() {
        completed_burst(BurstEnd::Reset).await;
    }

    #[tokio::test]
    async fn a_warmed_object_does_not_cross_server_or_rig_namespaces() {
        let root = tempfile::tempdir().unwrap();
        let ssh = SshConfig {
            host: "media.example.ts.net".into(), port: 2222, username: "fixture".into(),
            key_source: KeySource::Agent, host_key_policy: HostKeyPolicy::AcceptAny,
        };
        let kernel = KernelId::new();
        let principal = PrincipalId::new();
        let cache = |config: &SshConfig, kernel, principal| CasCache::bounded(FileStore::at_path(
            scoped_cache(root.path(), config, kernel, principal),
        ), MAX_OBJECT_BYTES);
        let bytes = b"fixture CAS object";
        let hash = ContentHash::from_data(bytes);
        let first = cache(&ssh, kernel, principal);
        let (_, source) = first.resolve::<ResolveError>(&hash, async { Ok(bytes.to_vec()) }).await.unwrap();
        assert_eq!(source, ResolveSource::Fetched);
        let (hit, source) = cache(&ssh, kernel, principal).resolve::<ResolveError>(
            &hash, async { panic!("authenticated warm hit must not fetch") },
        ).await.unwrap();
        assert_eq!(source, ResolveSource::Hit);
        assert_eq!(hit, bytes);
        let other_port = SshConfig { port: 2223, ..ssh.clone() };
        for other in [cache(&other_port, kernel, principal), cache(&ssh, KernelId::new(), principal), cache(&ssh, kernel, PrincipalId::new())] {
            let result = other.resolve(&hash, async { Err(ResolveError::object("cold miss")) }).await;
            assert_eq!(result.unwrap_err().message, "cold miss");
        }
    }

    #[test]
    fn large_object_is_rejected_before_allocating() {
        let err = object_buffer(MAX_OBJECT_BYTES as u64 + 1).unwrap_err();
        assert!(!err.redial);
        assert!(object_buffer(0).unwrap().is_empty());
        assert!(object_buffer(4).unwrap().capacity() >= 4);
    }

    #[test]
    fn only_transport_loss_is_retryable() {
        let denied = RpcError::Vfs { kind: VfsErrorKind::PermissionDenied, path: "fixture".into() };
        assert!(!ResolveError::from(denied).redial);
        assert!(!ResolveError::from(RpcError::ServerError("bad range".into())).redial);
        assert!(ResolveError::from(RpcError::NotConnected).redial);
        assert!(ResolveError::from(ConnectError::Ssh(SshError::Disconnected)).redial);
    }
}
