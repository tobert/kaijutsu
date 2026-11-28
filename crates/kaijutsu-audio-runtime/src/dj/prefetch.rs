//! Resolve and cache sample media on a separate SFTP runtime.
//! Results return to the DJ through an async channel.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_cas::ContentHash;
use kaijutsu_client::{CasResolver, SftpClient, SftpError, SshConfig};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::info;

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
}

/// Owns a dedicated multi-thread runtime for SFTP + cache IO off the DJ loop.
pub(crate) struct CasPrefetch {
    /// Dedicated runtime for SFTP + cache IO, off the DJ thread's own
    /// current-thread runtime.
    rt: tokio::runtime::Runtime,
    /// The resolver, connected lazily on the first CAS cue and reused after
    /// (one SSH transport for the session). Cleared on a transport error so the
    /// next cue reconnects.
    resolver: Arc<AsyncMutex<Option<Arc<CasResolver<SftpClient>>>>>,
    tx: UnboundedSender<PrefetchOutcome>,
}

impl CasPrefetch {
    /// Build the prefetch runtime and its outcome channel — the receiver
    /// half is handed back separately for the one caller allowed to drain it
    /// (`dj::thread::run_loop`'s `select!`; see the module doc).
    pub(crate) fn new() -> (Self, UnboundedReceiver<PrefetchOutcome>) {
        // One worker: prefetch is latency-tolerant (it runs under the prepare
        // horizon), and a single background thread keeps SFTP + the blocking
        // FileStore read off the render loop. Moving the cache IO onto
        // spawn_blocking is a known future improvement, not yet done.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("kaijutsu-cas-prefetch")
            .enable_all()
            .build()
            .expect("cas-prefetch tokio runtime");
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                rt,
                resolver: Arc::new(AsyncMutex::new(None)),
                tx,
            },
            rx,
        )
    }

    /// Kick off an async resolve of `hash`; the outcome (tagged with `mime`
    /// and `kind`) lands on the DJ thread's `select!` for
    /// [`super::audio::handle_prefetch_outcome`]. Lazily connects the
    /// resolver on first use over `config` (the same SSH key/host the RPC
    /// channel used).
    pub(crate) fn dispatch(&self, hash: ContentHash, mime: String, config: SshConfig, kind: PrefetchKind) {
        let slot = self.resolver.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = resolve_with_lazy_connect(&slot, &hash, config)
                .await
                .map_err(|e| e.to_string());
            // A closed receiver just means the DJ thread is shutting down.
            let _ = tx.send(PrefetchOutcome {
                mime,
                hash,
                kind,
                result,
            });
        });
    }
}

/// Per-object SFTP transfer timeout (recovers dead idle SSH connections without tripping healthy fetches).
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve `hash`, connecting the shared resolver on first use. A transport
/// failure OR a [`FETCH_TIMEOUT`] timeout (treated identically — a dead-but-
/// not-yet-RST'd transport looks exactly like a slow one from here) drops
/// the connection so it redials; a per-object failure (NotFound /
/// HashMismatch) leaves the healthy transport in place. Logs the happy path
/// too — hit/miss and timing, so a live debugging session has something to
/// read instead of silence.
async fn resolve_with_lazy_connect(
    slot: &AsyncMutex<Option<Arc<CasResolver<SftpClient>>>>,
    hash: &ContentHash,
    config: SshConfig,
) -> Result<Vec<u8>, SftpError> {
    // One reconnect-retry: a connection dropped while idle (server timeout) only
    // surfaces as a transport error on the *first* cue after the drop; retrying
    // once — after redialing — makes that flap invisible instead of skipping the
    // cue. A second transport failure is real, so return it.
    let mut redialed = false;
    loop {
        let resolver = get_or_connect(slot, &config).await?;
        let started = Instant::now();
        let outcome = match tokio::time::timeout(FETCH_TIMEOUT, resolver.resolve(hash)).await {
            Ok(inner) => inner,
            // A timeout is not a `SftpError` on its own — fold it into the
            // SAME "transport" bucket the redial logic below already
            // recognizes (`Ssh`/`Protocol`) rather than adding a third
            // never-redialed error class.
            Err(_elapsed) => Err(SftpError::Protocol(format!(
                "resolve timed out after {FETCH_TIMEOUT:?} — treating as a dead transport"
            ))),
        };
        match outcome {
            Ok((bytes, source)) => {
                info!(
                    "media resolved ({}) {} bytes in {}ms",
                    source.label(),
                    bytes.len(),
                    started.elapsed().as_millis()
                );
                return Ok(bytes);
            }
            Err(e) => {
                let transport = matches!(e, SftpError::Ssh(_) | SftpError::Protocol(_));
                if transport {
                    // Drop the dead transport so the next attempt/cue redials —
                    // but ONLY if the slot still holds the resolver that just
                    // failed. A concurrent cue may have already swapped in a
                    // fresh, healthy connection; clearing that blindly would
                    // thrash it.
                    reset_slot_if_same(slot, &resolver).await;
                }
                if transport && !redialed {
                    redialed = true;
                    // Log the redial — a silent retry here previously meant
                    // a placed clip just didn't sound, with no trace in the
                    // log.
                    info!("sftp transport stale; redialing");
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Get the shared resolver, connecting it on first use. Holding the slot lock
/// across `connect` also single-flights the dial: concurrent first cues wait,
/// then reuse the one connection.
async fn get_or_connect(
    slot: &AsyncMutex<Option<Arc<CasResolver<SftpClient>>>>,
    config: &SshConfig,
) -> Result<Arc<CasResolver<SftpClient>>, SftpError> {
    let mut guard = slot.lock().await;
    if guard.is_none() {
        let sftp = SftpClient::connect(config.clone()).await?;
        *guard = Some(Arc::new(CasResolver::with_xdg_cache(sftp)));
    }
    Ok(guard.as_ref().expect("resolver present").clone())
}

/// Clear the slot only if it still holds `failed` — so a concurrent cue's fresh
/// reconnection is never wiped by a late loser's error handler (the transport
/// slot-clearing race).
async fn reset_slot_if_same(
    slot: &AsyncMutex<Option<Arc<CasResolver<SftpClient>>>>,
    failed: &Arc<CasResolver<SftpClient>>,
) {
    let mut guard = slot.lock().await;
    if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, failed)) {
        *guard = None;
    }
}
