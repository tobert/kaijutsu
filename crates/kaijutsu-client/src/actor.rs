//! FSM-based RPC actor with explicit state transitions and typed errors.
//!
//! State machine: `Idle` (transient) -> `Connecting` -> `Connected` -> `Closing` -> `Cooldown` | `Terminal`.
//!
//! Invariants:
//! - A live `Link` exists only in `Connected`; all state transitions happen in `RpcActor::run`.
//! - Connect handshakes run in an owned `JoinHandle` (abortable cleanly without leaking state)
//!   with per-phase deadlines inside `CONNECT_TOTAL_BUDGET`.
//! - A liveness ping task during `Connected` catches RPC-layer wedges SSH keepalive misses.
//! - Close signals coalesce through `mpsc::channel(1)` (`try_send`; first failure wins).
//! - `instance` UUID is fixed at construction and reused for subscription dedupe across reconnects.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_types::{ContextId, KernelId};
use kaijutsu_types::{BlockFilter, BlockId, BlockQuery, BlockSnapshot, InputEdge, Status};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::constants::{
    BACKOFF_BASE, BACKOFF_MAX, CONNECT_TOTAL_BUDGET, PING_INTERVAL, PING_TIMEOUT,
    RPC_BIND_KERNEL_TIMEOUT, RPC_CALL_TIMEOUT, RPC_JOIN_CONTEXT_TIMEOUT, SSH_DIAL_TIMEOUT,
    SUBSCRIBE_TIMEOUT,
};
/// Depth of the actor-internal queue between a context feed's observer and the
/// consumer's receiver.
///
/// Deep enough that an ordinary streaming burst never backs up into the RPC
/// callback, shallow enough that a consumer which has stopped draining applies
/// backpressure the kernel can see and act on — it terminates a subscriber that
/// cannot keep up rather than dropping events behind its back.
const CONTEXT_FEED_QUEUE: usize = 256;

use crate::context_feed::{ContextMirror, FeedEvent, HydrateError};
use crate::rpc::{
    ContextInfo, EditorKeysReply, EditorState, Identity, InputState,
    PeerInfo, PingReply,
    StagedDriftInfo, SubmitResult, ToolSchema,
};
use crate::subscriptions::{
    BlockEventsForwarder, ConnectionStatus, EditorEventsForwarder, LedgerEventsForwarder,
    ServerEvent, TurnEventsForwarder,
};
use crate::{AudioClient, AudioHandle, ConnectError, KernelHandle, RpcClient, SshConfig, connect_ssh};

// ────────────────────────────────────────────────────────────────────────────
// Capacities
// ────────────────────────────────────────────────────────────────────────────

/// Channel capacity — when 32 commands are queued, callers block on send.
/// This is the natural backpressure: when the actor is saturated (or rejecting
/// commands during reconnect), senders wait.
const CHANNEL_CAPACITY: usize = 32;

/// Broadcast capacity for server events.
const EVENT_BROADCAST_CAPACITY: usize = 1024;

/// Broadcast capacity for connection status events.
const STATUS_BROADCAST_CAPACITY: usize = 16;


// ────────────────────────────────────────────────────────────────────────────
// Errors (public API)
// ────────────────────────────────────────────────────────────────────────────

/// Errors returned by every `ActorHandle` method.
///
/// Variants distinguish *why* a call didn't complete so callers can react
/// appropriately: a poller can quietly skip on `NotReady`, but a user-facing
/// command should surface `PermanentlyFailed` loudly.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CallError {
    /// The actor's FSM is in a state that can't serve this call right now.
    /// Includes the reason so callers can show useful UI ("connecting...",
    /// "next retry in 12s", etc.).
    #[error("not ready: {0}")]
    NotReady(NotReadyReason),

    /// Permanent failure — retries won't help. Auth rejected, host key
    /// mismatch, repeated subscribe wedge with no recovery path. Callers
    /// should surface this to the user.
    #[error("permanently failed: {0}")]
    PermanentlyFailed(String),

    /// RPC was attempted, the pipe was alive, and the kernel returned an
    /// error. Connection is still healthy; retry the call (with different
    /// args, presumably) if the caller wants to.
    #[error("RPC error: {0}")]
    Rpc(String),

    /// The VFS refused, and said why. Kept out of `Rpc` so callers branch on `kind`.
    #[error("{path}: {kind:?}")]
    Vfs {
        kind: kaijutsu_types::VfsErrorKind,
        path: String,
    },

    /// A gate or capability refused the call. Branch on `.kind` rather than retrying blindly.
    #[error("{0}")]
    Refused(kaijutsu_types::Refusal),

    /// Per-call deadline exceeded. Stops waiting for a reply without closing the connection.
    #[error("call timed out after {0:?}")]
    Timeout(Duration),

    /// The actor task is no longer running. Either an unrecoverable bug or
    /// shutdown in progress. Callers should stop sending commands.
    #[error("actor shut down")]
    Shutdown,
}

/// What a console assist call returns when the call itself completed: the
/// value, or the assist being unavailable on this connection.
pub type AssistReply<T> = Result<T, crate::console_assist::Unavailable>;

/// Why the actor declined to serve a call. Returned inside `CallError::NotReady`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum NotReadyReason {
    /// Transient bootstrap state before eager dial starts.
    #[error("idle")]
    Idle,
    /// Handshake in progress.
    #[error("connecting (attempt {attempt})")]
    Connecting { attempt: u32 },
    /// Last attempt failed; waiting before retrying.
    #[error("cooldown until {until_ms} ms (last error: {last_error})")]
    Cooldown {
        /// Unix-epoch milliseconds when the next attempt is allowed.
        until_ms: u64,
        /// Stringified error from the last attempt.
        last_error: String,
    },
    /// Connection is being torn down; reconnect will follow.
    #[error("closing")]
    Closing,
    /// Deliberately suspended by the caller (e.g. mobile app backgrounded).
    #[error("suspended")]
    Suspended,
}

// ────────────────────────────────────────────────────────────────────────────
// Internal state
// ────────────────────────────────────────────────────────────────────────────

/// Internal FSM state. Private — observers use `ConnectionStatus` instead.
#[derive(Debug)]
enum ActorState {
    /// Transient bootstrap state. The run loop dials immediately (eager
    /// connect), so the actor never rests here; it also serves as the
    /// placeholder `finish_closing` swaps in before computing the next state.
    Idle,
    Connecting {
        attempt: u32,
        started_at: Instant,
    },
    Connected {
        since: Instant,
    },
    Closing {
        cause: CloseCause,
        /// The reconnect attempt count carried in from the state we left, so
        /// `finish_closing` can compute the next backoff. 0 when we closed
        /// from a healthy `Connected` (the next reconnect is attempt 1).
        attempt: u32,
    },
    Cooldown {
        next_attempt: u32,
        until: Instant,
        last_error: String,
    },
    /// Parked cleanly by `ActorHandle::suspend()`. No transport or timer runs
    /// until `resume()` or `reconnect_now()`.
    Suspended,
    Terminal {
        reason: String,
    },
}

impl ActorState {
    fn name(&self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Connecting { .. } => "Connecting",
            Self::Connected { .. } => "Connected",
            Self::Closing { .. } => "Closing",
            Self::Cooldown { .. } => "Cooldown",
            Self::Suspended => "Suspended",
            Self::Terminal { .. } => "Terminal",
        }
    }
}

/// Why a Closing transition was initiated. Determines whether the next
/// state is Cooldown (retry) or Terminal (give up).
#[derive(Debug, Clone)]
enum CloseCause {
    /// A child task observed `Disconnected` on the RPC pipe.
    RpcError(String),
    /// Liveness ping deadline exceeded or ping returned an error.
    PingFailed(String),
    /// Server's bound kernel ID changed under us (kernel restart).
    KernelIdChanged { expected: KernelId, got: KernelId },
    /// External shutdown signal (mpsc closed).
    Shutdown,
}

impl CloseCause {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Shutdown)
    }

    fn to_error_string(&self) -> String {
        match self {
            Self::RpcError(s) => format!("rpc error: {s}"),
            Self::PingFailed(s) => format!("ping failed: {s}"),
            Self::KernelIdChanged { expected, got } => {
                format!("kernel ID changed: expected {expected}, got {got}")
            }
            Self::Shutdown => "shutdown".into(),
        }
    }
}

/// Outcome of the handshake task spawned during `Connecting`.
enum ConnectOutcome {
    Ok(BuiltConnection),
    Transient(String),
    Permanent(String),
}

/// A fully-built, subscribed-and-ready connection produced by the handshake.
///
/// The handshake task returns this; the actor's run loop moves it into
/// `RpcActor::connection` only on the `Ok` arm.
struct BuiltConnection {
    link: Link,
    kernel_id: KernelId,
    joined_context: Option<ContextId>,
}

/// A live connection and the capability it bound: a UI client's or an audio
/// daemon's. The server grants a key one or the other.
#[derive(Clone)]
enum Link {
    Ui { client: RpcClient, kernel: KernelHandle },
    Audio { client: AudioClient, audio: AudioHandle },
}

impl Link {
    fn abort(&self) {
        match self {
            Self::Ui { client, .. } => client.abort(),
            Self::Audio { client, .. } => client.abort(),
        }
    }

    /// The UI kernel, for the state only a UI connection has: context feeds
    /// and block events.
    fn ui_kernel(&self) -> Option<&KernelHandle> {
        match self {
            Self::Ui { kernel, .. } => Some(kernel),
            Self::Audio { .. } => None,
        }
    }

    async fn whoami(&self) -> Result<Identity, crate::RpcError> {
        match self {
            Self::Ui { client, .. } => client.whoami().await,
            Self::Audio { client, .. } => client.whoami().await,
        }
    }

    async fn ping(&self) -> Result<PingReply, crate::RpcError> {
        match self {
            Self::Ui { kernel, .. } => kernel.ping().await,
            Self::Audio { audio, .. } => audio.ping().await,
        }
    }

    async fn attach(&self, registration: &Registration) -> Result<PeerAttachResult, crate::RpcError> {
        match (self, registration) {
            (Self::Ui { kernel, .. }, Registration::Peer(config)) => kernel.attach_peer(config).await,
            (Self::Audio { audio, .. }, Registration::AudioNode(config, requests)) => {
                audio.attach_audio_node(config, requests.clone()).await
            }
            // The public handles cannot build either pair.
            _ => Err(crate::RpcError::Other("internal: registration for another kind of connection".into())),
        }
    }
}

/// Which connection an actor dials.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Subsystem {
    Ui,
    Audio,
}

/// Who this client is on the kernel, attached again on every reconnect.
#[derive(Clone)]
enum Registration {
    /// Roster presence.
    Peer(PeerConfig),
    /// An audio node, whose kernel requests arrive on the channel.
    AudioNode(PeerConfig, mpsc::Sender<AudioNodeInvocation>),
}

impl Registration {
    fn config(&self) -> &PeerConfig {
        match self {
            Self::Peer(config) | Self::AudioNode(config, _) => config,
        }
    }
}

/// Internal messages spawned child tasks send back to the actor loop.
///
/// Used so a long-running RPC (e.g., `join_context` against a slow kernel)
/// doesn't block the actor's main loop and the loop can still react to
/// close signals like a ping failure in the meantime.
enum InternalMsg {
    /// A `join_context` call returned successfully — update cached context.
    JoinedContext(ContextId),
    ContextHydrated {
        context_id: ContextId,
        sender: mpsc::Sender<FeedEvent>,
        result: Result<(ContextMirror, mpsc::Receiver<FeedEvent>), HydrateError>,
    },
}

struct ContextBootstrap {
    sender: mpsc::Sender<FeedEvent>,
    reply: oneshot::Sender<Result<ContextMirror, HydrateError>>,
    _cancel_on_drop: oneshot::Sender<()>,
}

impl ContextBootstrap {
    fn cancel(self) {
        let error = CallError::Rpc("context subscription canceled before hydration completed".into());
        let _ = self.reply.send(Err(HydrateError::Subscribe(error)));
    }
}

// ────────────────────────────────────────────────────────────────────────────
// RPC commands (internal mpsc payload)
// ────────────────────────────────────────────────────────────────────────────

/// The task a forwarded call runs as.
type RunningCall = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

/// A call that needs only the bound capability `C`. Given a connection it
/// returns the work to spawn. Given a refusal it replies at once and returns
/// nothing. It waits in the `Send` command channel; its future holds `!Send`
/// Cap'n Proto state and exists only on the actor's thread.
type BoundCall<C> = Box<
    dyn FnOnce(Result<(C, mpsc::Sender<CloseCause>), CallError>) -> Option<RunningCall> + Send,
>;

/// Internal command sent from `ActorHandle` → `RpcActor` via mpsc.
///
/// A named variant is for a call that reads or changes actor state, or that
/// uses the World capability. Every other RPC is a [`RpcCommand::Call`] or
/// [`RpcCommand::AudioCall`].
enum RpcCommand {
    /// A call that needs only the UI kernel (see [`BoundCall`]).
    Call(BoundCall<KernelHandle>),
    /// A call that needs only the audio capability.
    AudioCall(BoundCall<AudioHandle>),

    // ── Blocks / Change Feed ─────────────────────────────────────────────
    /// Follow one context's change feed; actor retains sender and re-subscribes across reconnects.
    SubscribeContext {
        context_id: ContextId,
        sender: mpsc::Sender<crate::context_feed::FeedEvent>,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    UnsubscribeContext {
        context_id: ContextId,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    HydrateContext {
        context_id: ContextId,
        sender: mpsc::Sender<FeedEvent>,
        reply: oneshot::Sender<Result<ContextMirror, HydrateError>>,
    },

    // ── World-level (handled inline) ─────────────────────────────────────
    Whoami {
        reply: oneshot::Sender<Result<Identity, CallError>>,
    },

    // ── Join Context (inline — updates actor state) ─────────────────────
    JoinContext {
        context_id: ContextId,
        reply: oneshot::Sender<Result<ContextId, CallError>>,
    },

    // ── Re-subscribe block events (inline — uses live connection) ───────
    /// Re-issue the block-events subscription scoped to the actor's current
    /// context. Recovers a subscription the server may have reaped after a
    /// sustained callback stall, without a full reconnect.
    ResubscribeBlocks {
        reply: oneshot::Sender<Result<(), CallError>>,
    },

    // ── Watched contexts (inline — updates actor state) ──────────────────
    /// Add/remove contexts from the extra watch set layered on top of the
    /// joined context, then re-issue the block-events subscription to match.
    /// Replies with the resulting watched set.
    WatchContexts {
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
        reply: oneshot::Sender<Result<Vec<ContextId>, CallError>>,
    },

    // ── Peers ────────────────────────────────────────────────────────────
    /// Attach this client, now and on every reconnect.
    Attach {
        registration: Registration,
        reply: oneshot::Sender<Result<PeerAttachResult, CallError>>,
    },

    // ── Mobile / explicit connection lifecycle (handled inline) ──────────
    /// Disconnect and park cleanly without reconnecting until resumed.
    Suspend {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    /// Leave `Suspended` or `Cooldown` and dial immediately.
    Resume {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    /// Drop any live or stalled transport and dial immediately from attempt 1.
    ReconnectNow {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
}

// ── Client-side peer types ──────────────────────────────────────────────────

/// Configuration for attaching as a peer to the kernel.
#[derive(Debug, Clone, Default)]
pub struct PeerConfig {
    pub nick: String,
    /// Unique-per-process token (a UUID minted once at startup) so two windows
    /// of the same `nick` coexist in the registry. Empty → keyed by nick.
    pub instance: String,
}

/// Result from a successful peer attachment.
#[derive(Debug, Clone)]
pub struct PeerAttachResult {
    pub nick: String,
}

/// A request the kernel sent an audio node daemon over `AudioNodeCommands`.
pub struct AudioNodeInvocation {
    pub action: String,
    pub params: Vec<u8>,
    pub reply: oneshot::Sender<Result<Vec<u8>, String>>,
}

impl RpcCommand {
    /// Send `Err(err)` on the command's reply channel without matching all fields.
    fn reply_err(self, err: CallError) {
        match self {
            Self::Call(call) => {
                // A refused call has replied already and returns no work.
                let _ = call(Err(err));
            }
            Self::AudioCall(call) => {
                let _ = call(Err(err));
            }
            Self::SubscribeContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::UnsubscribeContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::HydrateContext { reply, .. } => { let _ = reply.send(Err(HydrateError::Subscribe(err))); }
            Self::Whoami { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::JoinContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ResubscribeBlocks { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::WatchContexts { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Attach { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Suspend { reply } => { let _ = reply.send(Err(err)); }
            Self::Resume { reply } => { let _ = reply.send(Err(err)); }
            Self::ReconnectNow { reply } => { let _ = reply.send(Err(err)); }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Channel envelope (carries caller span)
// ────────────────────────────────────────────────────────────────────────────

/// Wraps an `RpcCommand` with the caller's tracing span so that actor-side
/// dispatch inherits the correct parent context.
struct ChannelCmd {
    command: RpcCommand,
    span: tracing::Span,
}

// ────────────────────────────────────────────────────────────────────────────
// ActorHandle (Send + Sync public API)
// ────────────────────────────────────────────────────────────────────────────

/// Send+Sync handle to an RPC actor running in a LocalSet.
///
/// Each method sends a command via a bounded mpsc channel and awaits the
/// oneshot reply. Backpressure: when 32 commands are queued, callers block
/// on `.send().await` until slots free up.
#[derive(Clone)]
pub struct ActorHandle {
    tx: mpsc::Sender<ChannelCmd>,
    event_tx: broadcast::Sender<ServerEvent>,
    status_tx: broadcast::Sender<ConnectionStatus>,
    /// Level-readable mirror of `status_tx` (late subscribers won't miss prior edges).
    status_watch_rx: watch::Receiver<ConnectionStatus>,
    /// Increments on each successful connection so callers can reject stale results.
    connection_epoch: Arc<AtomicU64>,
    /// MIDI hardware worker slot shared with block-events forwarders across reconnects.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    /// Open asks, kept current by the ledger push (see [`Self::ledger`]).
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
    /// Client's model of the kernel clock (`docs/time.md`), shared across reconnects.
    clock: crate::KernelClockHandle,
}

/// The receiving end of a [`ActorHandle::never_answers_for_test`] handle's
/// command channel. Hold it for the life of the test: dropping it closes the
/// channel, and every call on the handle then fails fast instead of waiting.
#[doc(hidden)]
pub struct UnansweredCommands(mpsc::Receiver<ChannelCmd>);

impl UnansweredCommands {
    /// Take one issued command off the channel without answering it. The
    /// returned value owns the reply channel, so holding it keeps the
    /// caller waiting and dropping it ends the wait with `Shutdown`.
    pub async fn recv(&mut self) -> Option<impl Send + use<>> {
        self.0.recv().await
    }
}

impl ActorHandle {
    /// Test handle whose command channel accepts commands without answering them.
    #[doc(hidden)]
    pub fn never_answers_for_test() -> (Self, UnansweredCommands) {
        let (handle, commands, _status) = Self::with_status_for_test();
        (handle, commands)
    }

    /// The same, with the sender behind `watch_status`, for a test that walks
    /// a consumer through connection states. Keep the sender alive: the actor
    /// holds its own for as long as it runs.
    #[doc(hidden)]
    pub fn with_status_for_test() -> (Self, UnansweredCommands, watch::Sender<ConnectionStatus>) {
        let (tx, rx) = mpsc::channel::<ChannelCmd>(CHANNEL_CAPACITY);
        let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let (status_tx, _) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (status_watch_tx, status_watch_rx) = watch::channel(ConnectionStatus::Idle);
        let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());
        let handle = Self {
            tx,
            event_tx,
            status_tx,
            status_watch_rx,
            connection_epoch: Arc::new(AtomicU64::new(0)),
            midi_exchange: crate::midi_exchange::MidiExchangeSlot::new(),
            ledger_tx,
            clock: crate::KernelClockHandle::new(),
        };
        (handle, UnansweredCommands(rx), status_watch_tx)
    }

    /// Generic send helper — creates a oneshot, sends the command, awaits reply.
    async fn send<T: Send + 'static>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, CallError>>) -> RpcCommand,
    ) -> Result<T, CallError> {
        let (reply, rx) = oneshot::channel();
        let cmd = ChannelCmd {
            command: build(reply),
            span: tracing::Span::current(),
        };
        self.tx.send(cmd).await.map_err(|_| CallError::Shutdown)?;
        rx.await.map_err(|_| CallError::Shutdown)?
    }

    /// Run one kernel call on the live connection, within [`RPC_CALL_TIMEOUT`].
    async fn call<T, F>(&self, f: F) -> Result<T, CallError>
    where
        T: Send + 'static,
        F: AsyncFnOnce(KernelHandle) -> Result<T, crate::RpcError> + Send + 'static,
    {
        self.call_within(RPC_CALL_TIMEOUT, f).await
    }

    /// [`Self::call`] with its own deadline.
    async fn call_within<T, F>(&self, deadline: Duration, f: F) -> Result<T, CallError>
    where
        T: Send + 'static,
        F: AsyncFnOnce(KernelHandle) -> Result<T, crate::RpcError> + Send + 'static,
    {
        let span = tracing::Span::current();
        self.send(|reply| RpcCommand::Call(bound_call(f, deadline, span, reply))).await
    }

    /// The bound kernel id while connected, or `None` before the first
    /// handshake completes (or while disconnected).
    pub fn bound_kernel_id(&self) -> Option<KernelId> {
        match self.current_status() {
            ConnectionStatus::Connected { kernel_id, .. } => Some(kernel_id),
            _ => None,
        }
    }

    // ── Subscriptions ────────────────────────────────────────────────────

    // ── Kernel clock (`docs/time.md`) ────────────────────────────────────

    /// Current wallclock in the kernel's domain (identity until the first ping lands).
    pub fn kernel_now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    /// The shared handle itself, for a thread that stamps without an
    /// `ActorHandle` in reach (the ALSA capture thread).
    pub fn clock_handle(&self) -> crate::KernelClockHandle {
        self.clock.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.event_tx.subscribe()
    }

    /// The open asks, kept current across reconnects. Each (re)connect
    /// lists the queue and subscribes from that listing's generation, and
    /// every push is folded in (`crate::ledger`). Watch it and diff against
    /// what a surface shows; nothing here polls.
    pub fn ledger(&self) -> watch::Receiver<crate::ledger::LedgerState> {
        self.ledger_tx.subscribe()
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<ConnectionStatus> {
        self.status_tx.subscribe()
    }

    /// The current connection status as a *level* (the latest value), readable
    /// at any time without racing the one-shot transition broadcast. A caller
    /// that comes up after the actor already reached `Connected` still reads
    /// `Connected` here — unlike [`Self::subscribe_status`], which only
    /// delivers transitions that happen after the subscription.
    ///
    /// Because this mirrors only the *latest* value, rapid back-to-back
    /// transitions can coalesce (e.g. the transient `Closing` before `Cooldown`
    /// may never be observed here). For the full transition stream — e.g. to
    /// drive UI through every state — use [`Self::subscribe_status`].
    pub fn current_status(&self) -> ConnectionStatus {
        self.status_watch_rx.borrow().clone()
    }

    /// Monotonic epoch for the live transport. It changes only after a
    /// successful handshake, before that connection is announced as live.
    pub fn connection_epoch(&self) -> u64 {
        self.connection_epoch.load(Ordering::Acquire)
    }

    /// A `watch` receiver for connection status. `watch_status().wait_for(..)`
    /// checks the current value *before* awaiting a change, so a level
    /// condition like "reached Connected" cannot be missed by a late
    /// subscriber. Use this (not `subscribe_status`) to gate on a state.
    ///
    /// Latest-value semantics apply (see [`Self::current_status`]): intermediate
    /// transitions can coalesce, so don't use this to count or observe every
    /// edge — use [`Self::subscribe_status`] for the full stream.
    pub fn watch_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status_watch_rx.clone()
    }

    /// Tear down any active connection and park the actor without reconnecting.
    ///
    /// Intended for mobile backgrounding / Doze so the actor does not burn
    /// battery retrying in the background. Idempotent when already suspended;
    /// returns `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn suspend(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::Suspend { reply }).await
    }

    /// Resume a suspended actor (or wake one waiting in cooldown) and dial
    /// immediately. Idempotent when already connecting or connected; returns
    /// `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn resume(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::Resume { reply }).await
    }

    /// Drop any active or in-flight transport and dial immediately from
    /// attempt 1. Useful after a mobile network handoff (Wi-Fi ↔ cellular or
    /// tailnet reconnect) where an existing socket may be silently wedged.
    /// Returns `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn reconnect_now(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::ReconnectNow { reply }).await
    }

    // ── Drift ────────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn drift_queue(&self) -> Result<Vec<StagedDriftInfo>, CallError> {
        self.call(async move |k| k.drift_queue().await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn drift_cancel(&self, staged_id: u64) -> Result<bool, CallError> {
        self.call(async move |k| k.drift_cancel(staged_id).await).await
    }

    // ── Context ──────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_context_id(&self) -> Result<(ContextId, String), CallError> {
        self.call(async move |k| k.get_context_id().await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn list_contexts(&self) -> Result<Vec<ContextInfo>, CallError> {
        self.call(async move |k| k.list_contexts().await).await
    }

    /// List contexts with the authenticated caller's root console, when provided.
    #[tracing::instrument(skip(self))]
    pub async fn list_contexts_with_root(&self) -> Result<(Vec<ContextInfo>, Option<ContextId>), CallError> {
        self.call(async move |k| k.list_contexts_with_root().await).await
    }

    /// List every track's live state. Empty when no tracks exist or no beat scheduler is running.
    #[tracing::instrument(skip(self))]
    pub async fn list_tracks(&self) -> Result<Vec<crate::rpc::TrackInfo>, CallError> {
        self.call(async move |k| k.list_tracks().await).await
    }

    /// List discoverable skills for the connection's active authorized context.
    #[tracing::instrument(skip(self))]
    pub async fn list_skills(&self) -> Result<Vec<crate::rpc::SkillMetadata>, CallError> {
        self.call(async move |k| k.list_skills().await).await
    }

    /// Read one skill by exact slug or canonical `kj://skills/<slug>/SKILL.md`.
    #[tracing::instrument(skip(self, name_or_uri))]
    pub async fn read_skill(&self, name_or_uri: &str) -> Result<String, CallError> {
        let name_or_uri = name_or_uri.to_string();
        self.call(async move |k| k.read_skill(&name_or_uri).await).await
    }

    /// Pull streaming block text tails using opaque `gen` tokens and 0-based
    /// Unicode scalar (`char`) offsets (`have`, `len`).
    #[tracing::instrument(skip(self, requests))]
    pub async fn read_text(
        &self,
        context_id: ContextId,
        requests: Vec<kaijutsu_types::TextReadRequest>,
        wait_ms: u64,
    ) -> Result<kaijutsu_types::TextReadResponse, CallError> {
        self.call(async move |k| k.read_text(context_id, &requests, wait_ms).await).await
    }

    /// Recursive VFS snapshot listing (depth/cap clamped kernel-side).
    #[tracing::instrument(skip(self))]
    pub async fn vfs_snapshot(
        &self,
        path: &str,
        depth: u32,
        max_entries: u32,
    ) -> Result<crate::rpc::SnapshotResult, CallError> {
        let path = path.to_string();
        self.call(async move |k| k.vfs_snapshot(&path, depth, max_entries).await).await
    }

    /// Author one block over RPC. See `crate::rpc::AuthorBlock` for the
    /// field meanings and `docs/storage.md`, "The feed is read-only, and
    /// that is the whole client contract", for why this exists.
    pub async fn author_block(
        &self,
        req: crate::rpc::AuthorBlock,
    ) -> Result<BlockId, CallError> {
        self.call(async move |k| k.author_block(&req).await).await
    }

    /// Complete an already-authored block.
    pub async fn complete_block(
        &self,
        context_id: ContextId,
        block_id: BlockId,
        status: Status,
        is_error: bool,
        exit_code: Option<i32>,
    ) -> Result<(), CallError> {
        self.call(async move |k| k.complete_block(context_id, &block_id, status, is_error, exit_code).await).await
    }

    /// DB-driven label lookup — see `KernelHandle::resolve_context_label`.
    /// `Ok(None)` means no context currently holds this label.
    #[tracing::instrument(skip(self))]
    pub async fn resolve_context_label(
        &self,
        label: &str,
    ) -> Result<Option<crate::rpc::ContextInfo>, CallError> {
        let label = label.to_string();
        self.call(async move |k| k.resolve_context_label(&label).await).await
    }

    // ── Blocks / Change Feed ─────────────────────────────────────────────

    #[tracing::instrument(skip(self, query))]
    pub async fn get_blocks_query(
        &self,
        context_id: ContextId,
        query: BlockQuery,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.call(async move |k| k.get_blocks(context_id, &query).await).await
    }

    /// Follow one context's change feed.
    ///
    /// The returned receiver outlives reconnects: the actor re-subscribes and
    /// emits [`FeedEvent::Resubscribed`] so consumers can refetch via
    /// [`Self::get_blocks_versioned`]. Subscribing while disconnected queues
    /// until the next connection; subscribing twice replaces the first receiver.
    #[tracing::instrument(skip(self))]
    pub async fn subscribe_context(
        &self,
        context_id: ContextId,
    ) -> Result<mpsc::Receiver<crate::context_feed::FeedEvent>, CallError> {
        let (sender, receiver) = mpsc::channel(CONTEXT_FEED_QUEUE);
        self.send(|reply| RpcCommand::SubscribeContext {
            context_id,
            sender,
            reply,
        })
        .await?;
        Ok(receiver)
    }

    /// Request removal of this feed from the actor’s reconnect list. Drop
    /// the receiver to end the active feed, even if the command queue is full.
    pub fn unsubscribe_context(&self, context_id: ContextId) {
        let (reply, _rx) = oneshot::channel();
        let cmd = ChannelCmd {
            command: RpcCommand::UnsubscribeContext { context_id, reply },
            span: tracing::Span::current(),
        };
        if let Err(e) = self.tx.try_send(cmd) {
            log::warn!(
                "unsubscribe_context({context_id}) not delivered ({e}); the feed is released when its receiver is dropped"
            );
        }
    }

    /// Subscribe to a context's change feed and hydrate a fresh
    /// [`crate::ContextMirror`] over it. Unlike recording subscription intent,
    /// this waits for the server to acknowledge the subscription before fetching
    /// a versioned snapshot on the same connection.
    pub async fn hydrate_context(
        &self,
        context_id: ContextId,
    ) -> Result<(ContextMirror, mpsc::Receiver<FeedEvent>), HydrateError> {
        let (sender, receiver) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (reply, answer) = oneshot::channel();
        let cmd = ChannelCmd {
            command: RpcCommand::HydrateContext { context_id, sender, reply },
            span: tracing::Span::current(),
        };
        self.tx.send(cmd).await.map_err(|_| HydrateError::Subscribe(CallError::Shutdown))?;
        let mirror = answer.await.map_err(|_| HydrateError::Subscribe(CallError::Shutdown))??;
        Ok((mirror, receiver))
    }

    /// Fetch a versioned full snapshot for `context_id` (used for initial
    /// hydration and `FeedEvent::Resubscribed` / `Desynced` recovery).
    pub async fn fetch_context_snapshot(
        &self,
        context_id: ContextId,
    ) -> Result<(Vec<BlockSnapshot>, u64), CallError> {
        self.get_blocks_versioned(context_id, BlockQuery::All).await
    }

    /// Query blocks and keep the context version they were read at atomically.
    #[tracing::instrument(skip(self, query))]
    pub async fn get_blocks_versioned(
        &self,
        context_id: ContextId,
        query: BlockQuery,
    ) -> Result<(Vec<BlockSnapshot>, u64), CallError> {
        self.call(async move |k| k.get_blocks_versioned(context_id, &query).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_block(
        &self,
        context_id: ContextId,
        block_id: BlockId,
    ) -> Result<Option<BlockSnapshot>, CallError> {
        let mut blocks = self
            .get_blocks_query(context_id, BlockQuery::ByIds(vec![block_id]))
            .await?;
        Ok(blocks.pop())
    }

    #[tracing::instrument(skip(self, block_ids))]
    pub async fn get_blocks(
        &self,
        context_id: ContextId,
        block_ids: Vec<BlockId>,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::ByIds(block_ids))
            .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_all_blocks(
        &self,
        context_id: ContextId,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::All).await
    }

    #[tracing::instrument(skip(self, filter))]
    pub async fn query_blocks(
        &self,
        context_id: ContextId,
        filter: BlockFilter,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::ByFilter(filter))
            .await
    }

    /// Projected revision of a context's block document, no oplog bytes.
    #[tracing::instrument(skip(self))]
    pub async fn get_context_version(&self, context_id: ContextId) -> Result<u64, CallError> {
        self.call(async move |k| k.get_context_version(context_id).await).await
    }

    /// Whether a context has a turn executing right now
    /// (`Kernel::turn_in_flight`). A fallback poll for a caller that cannot
    /// reach the kernel's turn-liveness registry directly, not a primary
    /// signal — the change feed and turn events answer faster.
    #[tracing::instrument(skip(self))]
    pub async fn turn_in_flight(&self, context_id: ContextId) -> Result<bool, CallError> {
        self.call(async move |k| k.turn_in_flight(context_id).await).await
    }

    // ── Shell / Execution ────────────────────────────────────────────────

    #[tracing::instrument(skip(self, code))]
    pub async fn shell_execute(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<BlockId, CallError> {
        let submission = self.shell_submit(code, context_id, user_initiated).await?;
        match submission.refusal {
            Some(refusal) => Err(CallError::Refused(refusal)),
            None => Ok(submission.command_block_id),
        }
    }

    #[tracing::instrument(skip(self, code))]
    pub async fn shell_submit(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<crate::rpc::ShellSubmission, CallError> {
        self.shell_submit_with_causal(code, context_id, user_initiated, None)
            .await
    }

    pub async fn shell_submit_with_causal(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
        causal_json: Option<String>,
    ) -> Result<crate::rpc::ShellSubmission, CallError> {
        let code = code.to_string();
        self.call(async move |k| {
            k.shell_submit_with_causal(&code, context_id, user_initiated, causal_json.as_deref())
                .await
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn set_block_excluded(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        excluded: bool,
    ) -> Result<u64, CallError> {
        let block_id = *block_id;
        self.call(async move |k| k.set_block_excluded(context_id, &block_id, excluded).await).await
    }

    // ── Shell Variables ─────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_context_cwd(
        &self,
        context_id: ContextId,
    ) -> Result<Option<String>, CallError> {
        self.call(async move |k| k.get_context_cwd(context_id).await).await
    }

    #[tracing::instrument(skip(self, path))]
    pub async fn set_context_cwd(
        &self,
        context_id: ContextId,
        path: &str,
    ) -> Result<(), CallError> {
        let path = path.to_string();
        self.call(async move |k| k.set_context_cwd(context_id, &path).await).await
    }

    /// Replace this connection's MCP servers for `context_id`; an empty
    /// list withdraws them. The kernel stops them when this connection
    /// closes, so a caller redeclares after a reconnect.
    #[tracing::instrument(skip(self, servers))]
    pub async fn declare_context_mcp_servers(
        &self,
        context_id: ContextId,
        servers: Vec<crate::rpc::ContextMcpServerDecl>,
    ) -> Result<Result<Vec<String>, crate::rpc::ContextMcpRefusal>, CallError> {
        // Starting servers spawns processes and waits on each handshake,
        // which can outlast the request tier.
        let deadline = kaijutsu_types::timeout::tiers::WORK;
        self.call_within(deadline, async move |k| k.declare_context_mcp_servers(context_id, &servers).await).await
    }

    #[tracing::instrument(skip(self, argv))]
    pub async fn execute_kj(
        &self,
        context_id: ContextId,
        argv: Vec<String>,
    ) -> Result<crate::rpc::KjExecutionResult, CallError> {
        // Structured commands use the gate-aware deadline. The server owns
        // accepted execution; a client timeout only stops this wait.
        let deadline = kaijutsu_types::timeout::gate::CLIENT_CALL;
        self.call_within(deadline, async move |k| k.execute_kj(context_id, &argv).await).await
    }

    /// Run `argv` authoring no blocks (client bookkeeping only, e.g. ledger polling).
    #[tracing::instrument(skip(self, argv))]
    pub async fn execute_kj_quiet(
        &self,
        context_id: ContextId,
        argv: Vec<String>,
    ) -> Result<crate::rpc::KjExecutionResult, CallError> {
        // A quiet run still reaches the gate; it just authors no blocks.
        let deadline = kaijutsu_types::timeout::gate::CLIENT_CALL;
        self.call_within(deadline, async move |k| k.execute_kj_quiet(context_id, &argv).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_kj_command_catalog(
        &self,
        context_id: ContextId,
    ) -> Result<Vec<crate::rpc::KjCommandInfo>, CallError> {
        self.call(async move |k| k.get_kj_command_catalog(context_id).await).await
    }

    /// Asks matching `filter`, with the generation they were read at.
    /// [`Self::ledger`] already holds the open asks; this is for history and
    /// filtered views.
    #[tracing::instrument(skip(self))]
    pub async fn list_asks(&self, filter: kaijutsu_types::AskFilter) -> Result<crate::rpc::AskListing, CallError> {
        self.call(async move |k| k.list_asks(&filter).await).await
    }

    /// One ask's full record, or `None` when no such ask exists.
    #[tracing::instrument(skip(self))]
    pub async fn get_ask(&self, request_id: String) -> Result<Option<kaijutsu_types::AskDetail>, CallError> {
        self.call(async move |k| k.get_ask(&request_id).await).await
    }

    /// Answer an ask as this connection's principal. Recorded in the ledger;
    /// no block is authored. The inner `Err` is the ledger declining.
    #[tracing::instrument(skip(self))]
    pub async fn decide_ask(
        &self,
        request_id: String,
        verdict: kaijutsu_types::AskVerdict,
        remember: Option<kaijutsu_types::Remember>,
    ) -> Result<crate::rpc::AskAnswer, CallError> {
        self.call(async move |k| k.decide_ask(&request_id, verdict, remember).await).await
    }

    /// The owner's console assist state. The inner `Err` is the assist being
    /// unavailable (unimplemented, or an answer this client cannot decode);
    /// report it as unavailable and never fall back to another path. On
    /// demand only: nothing here runs on connect or reconnect.
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_status(&self, console: ContextId) -> Result<AssistReply<crate::console_assist::AssistState>, CallError> {
        self.call(async move |k| crate::console_assist::split(k.console_assist_status(console)).await).await
    }

    /// Start one assisted turn. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self, text))]
    pub async fn console_assist_submit(
        &self,
        console: ContextId,
        text: String,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Submitted>>, CallError> {
        self.call(async move |k| crate::console_assist::split(k.console_assist_submit(console, &text)).await).await
    }

    /// Allow or deny a proposal. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_decide(
        &self,
        ask_id: String,
        allow: bool,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Decided>>, CallError> {
        self.call(async move |k| crate::console_assist::split(k.console_assist_decide(&ask_id, allow)).await).await
    }

    /// Stop the assist. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_stop(
        &self,
        console: ContextId,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Stopped>>, CallError> {
        self.call(async move |k| crate::console_assist::split(k.console_assist_stop(console)).await).await
    }

    /// Reassign a pending ask; naming yourself takes it over.
    #[tracing::instrument(skip(self))]
    pub async fn escalate_ask(&self, request_id: String, to: Option<kaijutsu_types::PrincipalId>) -> Result<crate::rpc::AskAnswer, CallError> {
        self.call(async move |k| k.escalate_ask(&request_id, to).await).await
    }

    // ── Kernel-hosted kaish REPL (Ctrl+Z) ──

    #[tracing::instrument(skip(self))]
    pub async fn repl_attach(
        &self,
        context_id: ContextId,
        client_label: String,
    ) -> Result<crate::rpc::ReplSnapshot, CallError> {
        self.call(async move |k| k.repl_attach(context_id, &client_label).await).await
    }

    #[tracing::instrument(skip(self, code))]
    pub async fn repl_exec(
        &self,
        repl_id: u64,
        code: String,
    ) -> Result<crate::rpc::ReplExecReply, CallError> {
        self.call_within(Duration::from_secs(600), async move |k| k.repl_exec(repl_id, &code).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn repl_interrupt(&self, repl_id: u64) -> Result<bool, CallError> {
        self.call(async move |k| k.repl_interrupt(repl_id).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn repl_reset(&self, repl_id: u64) -> Result<crate::rpc::ReplSnapshot, CallError> {
        self.call(async move |k| k.repl_reset(repl_id).await).await
    }

    // ── Per-client durable view state ──

    #[tracing::instrument(skip(self))]
    pub async fn set_last_context(
        &self,
        client_id: &str,
        context_id: ContextId,
    ) -> Result<(), CallError> {
        let client_id = client_id.to_string();
        self.call(async move |k| k.set_last_context(&client_id, context_id).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_client_view(&self, client_id: &str) -> Result<Option<ContextId>, CallError> {
        let client_id = client_id.to_string();
        self.call(async move |k| k.get_client_view(&client_id).await).await
    }

    // ── Input Document ──────────────────────────────────────────────────

    #[tracing::instrument(skip(self, insert))]
    pub async fn edit_input(
        &self,
        context_id: ContextId,
        pos: u64,
        insert: &str,
        delete: u64,
    ) -> Result<u64, CallError> {
        let insert = insert.to_string();
        self.call(async move |k| k.edit_input(context_id, pos, &insert, delete).await).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_input_state(&self, context_id: ContextId) -> Result<InputState, CallError> {
        self.call(async move |k| k.get_input_state(context_id).await).await
    }

    /// Submit the input document. Sends no edge — see
    /// [`Self::submit_input_with_edge`] for a caller that can say what it
    /// had shown.
    #[tracing::instrument(skip(self))]
    pub async fn submit_input(
        &self,
        context_id: ContextId,
        is_shell: bool,
    ) -> Result<SubmitResult, CallError> {
        self.submit_input_with_edge(context_id, is_shell, None)
            .await
    }

    /// Submit the input document, optionally attaching the client's edge of seen context.
    #[tracing::instrument(skip(self))]
    pub async fn submit_input_with_edge(
        &self,
        context_id: ContextId,
        is_shell: bool,
        edge: Option<InputEdge>,
    ) -> Result<SubmitResult, CallError> {
        self.call(async move |k| k.submit_input_with_edge(context_id, is_shell, edge).await).await
    }

    /// Submit the caller's own root console draft over this actor's SSH session.
    #[tracing::instrument(skip(self, expected_text))]
    pub async fn submit_shell_draft(
        &self,
        context_id: ContextId,
        expected_text: String,
    ) -> Result<SubmitResult, CallError> {
        self.call(async move |k| k.submit_shell_draft(context_id, &expected_text).await).await
    }

    /// Read a whole VFS file through the kernel's `Vfs` capability.
    #[tracing::instrument(skip(self))]
    pub async fn vfs_read_all(&self, path: impl Into<String> + std::fmt::Debug) -> Result<Vec<u8>, CallError> {
        let path = path.into();
        self.call(async move |k| k.vfs_read_all(&path).await).await
    }

    // ── Editor (vi) ──────────────────────────────────────────────────────

    /// Feed a vi key sequence (kernel notation: `"i"`, `"<Esc>"`, `"dw"`) to an
    /// open editor session and return the resulting [`EditorState`] with the
    /// text the keys yanked, if any. The push subscription also echoes the
    /// state, so the renderer normally updates from there; the yank comes
    /// only on this reply.
    #[tracing::instrument(skip(self, keys))]
    pub async fn editor_keys(
        &self,
        session_id: u64,
        keys: &str,
    ) -> Result<EditorKeysReply, CallError> {
        let keys = keys.to_string();
        self.call(async move |k| k.editor_keys_reply(session_id, &keys).await).await
    }

    /// Insert `text` at the cursor (raw paste; refuses while `:` command line is open).
    #[tracing::instrument(skip(self, text))]
    pub async fn editor_insert(
        &self,
        session_id: u64,
        text: &str,
    ) -> Result<EditorState, CallError> {
        let text = text.to_string();
        self.call(async move |k| k.editor_insert(session_id, &text).await).await
    }

    /// Send local editor register writes to the kernel (echoed to other connections only).
    #[tracing::instrument(skip(self, writes))]
    pub async fn registers_put(&self, writes: Vec<kaijutsu_types::editor::RegisterWrite>) -> Result<(), CallError> {
        self.call(async move |k| k.registers_put(&writes).await).await
    }

    /// The caller's text registers as the kernel holds them, for a client
    /// that replaces its own with them (`Registers::replace_text`).
    #[tracing::instrument(skip(self))]
    pub async fn registers_get(&self) -> Result<Vec<kaijutsu_types::editor::RegisterText>, CallError> {
        self.call(async move |k| k.registers_get().await).await
    }

    // ── Tool Execution ───────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_tool_schemas(&self) -> Result<Vec<ToolSchema>, CallError> {
        self.call(async move |k| k.get_tool_schemas().await).await
    }

    // ── LLM ──────────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self, content))]
    pub async fn prompt(
        &self,
        content: &str,
        context_id: ContextId,
    ) -> Result<String, CallError> {
        self.prompt_with_source(content, context_id, None).await
    }

    pub async fn prompt_with_source(
        &self,
        content: &str,
        context_id: ContextId,
        input_source: Option<String>,
    ) -> Result<String, CallError> {
        let content = content.to_string();
        self.call(async move |k| k.prompt_with_source(&content, context_id, input_source.as_deref()).await).await
    }

    /// Read a kernel-owned config file's content (e.g. `theme.toml`) over RPC.
    #[tracing::instrument(skip(self))]
    pub async fn get_config(&self, path: String) -> Result<String, CallError> {
        self.call(async move |k| k.get_config(&path).await).await
    }

    // ── Timeline ─────────────────────────────────────────────────────────

    // ── Kernel Info ──────────────────────────────────────────────────────

    // ── Interrupt ───────────────────────────────────────────────────────

    /// Keyboard interrupts target active turns. An unconditional interrupt also
    /// closes a yielded continuation. The turn can still end between RPCs.
    pub async fn interrupt_if_active(
        &self,
        context_id: ContextId,
        immediate: bool,
    ) -> Result<bool, CallError> {
        if !self.turn_in_flight(context_id).await? {
            return Ok(false);
        }
        self.interrupt_context(context_id, immediate).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn interrupt_context(
        &self,
        context_id: ContextId,
        immediate: bool,
    ) -> Result<bool, CallError> {
        self.call(async move |k| k.interrupt_context(context_id, immediate).await).await
    }

    // ── Join Context ─────────────────────────────────────────────────────

    /// Join an existing context. Updates the actor's internal context so
    /// reconnects re-join the same context automatically.
    ///
    /// Note: the `instance` is fixed at actor construction; this method
    /// does NOT accept an `instance` argument anymore.
    #[tracing::instrument(skip(self))]
    pub async fn join_context(
        &self,
        context_id: ContextId,
    ) -> Result<ContextId, CallError> {
        self.send(|reply| RpcCommand::JoinContext {
            context_id,
            reply,
        })
        .await
    }

    /// Re-issue the block-events subscription, scoped to the actor's current
    /// context. Use to recover delivery the server may have reaped after a
    /// sustained callback stall (e.g. after an MCP shell call times out)
    /// without forcing a full reconnect. Best-effort: returns once the actor
    /// has dispatched the re-subscribe.
    #[tracing::instrument(skip(self))]
    pub async fn resubscribe_blocks(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::ResubscribeBlocks { reply })
            .await
    }

    /// Add or remove contexts from this client's extra block-event watch set
    /// (layered on top of the joined context). No-op for kernel-wide clients.
    #[tracing::instrument(skip(self))]
    pub async fn watch_contexts(
        &self,
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
    ) -> Result<Vec<ContextId>, CallError> {
        self.send(|reply| RpcCommand::WatchContexts { add, remove, reply })
            .await
    }

    // ── World-level ──────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn whoami(&self) -> Result<Identity, CallError> {
        self.send(|reply| RpcCommand::Whoami { reply }).await
    }

    // ── Peers ────────────────────────────────────────────────────────────

    /// Announce this client on the kernel's roster. Presence only: the kernel
    /// never calls back. The nick belongs to this principal; another
    /// principal's attach under it is refused. Re-attached on every reconnect.
    #[tracing::instrument(skip(self, config))]
    pub async fn attach_peer(&self, config: PeerConfig) -> Result<PeerAttachResult, CallError> {
        self.send(|reply| RpcCommand::Attach { registration: Registration::Peer(config), reply }).await
    }

    /// List all peers currently attached to the kernel.
    #[tracing::instrument(skip(self))]
    pub async fn list_peers(&self) -> Result<Vec<PeerInfo>, CallError> {
        self.call(async move |k| k.list_peers().await).await
    }
}

/// Package `f` as a [`BoundCall`] that runs within `deadline` and answers `reply`.
fn bound_call<C, T, F>(
    f: F,
    deadline: Duration,
    span: tracing::Span,
    reply: oneshot::Sender<Result<T, CallError>>,
) -> BoundCall<C>
where
    C: 'static,
    T: Send + 'static,
    F: AsyncFnOnce(C) -> Result<T, crate::RpcError> + Send + 'static,
{
    use tracing::Instrument as _;
    Box::new(move |connection| match connection {
        Ok((capability, close_tx)) => Some(Box::pin(
            async move {
                let result = run_rpc_call_with_deadline(f(capability), &close_tx, deadline).await;
                let _ = reply.send(result);
            }
            .instrument(span),
        ) as RunningCall),
        Err(error) => {
            let _ = reply.send(Err(error));
            None
        }
    })
}

// ────────────────────────────────────────────────────────────────────────────
// AudioActorHandle
// ────────────────────────────────────────────────────────────────────────────

/// Send+Sync handle to an audio daemon's actor ([`spawn_audio_actor`]). It
/// reconnects as [`ActorHandle`] does and offers what `kaijutsu-audio` serves.
#[derive(Clone)]
pub struct AudioActorHandle(ActorHandle);

impl AudioActorHandle {
    /// See [`ActorHandle::with_status_for_test`].
    #[doc(hidden)]
    pub fn with_status_for_test() -> (Self, UnansweredCommands, watch::Sender<ConnectionStatus>) {
        let (handle, commands, status) = ActorHandle::with_status_for_test();
        (Self(handle), commands, status)
    }

    async fn call<T, F>(&self, f: F) -> Result<T, CallError>
    where
        T: Send + 'static,
        F: AsyncFnOnce(AudioHandle) -> Result<T, crate::RpcError> + Send + 'static,
    {
        let span = tracing::Span::current();
        self.0.send(|reply| RpcCommand::AudioCall(bound_call(f, RPC_CALL_TIMEOUT, span, reply))).await
    }

    /// See [`ActorHandle::subscribe_events`].
    pub fn subscribe_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.0.subscribe_events()
    }

    /// See [`ActorHandle::subscribe_status`].
    pub fn subscribe_status(&self) -> broadcast::Receiver<ConnectionStatus> {
        self.0.subscribe_status()
    }

    /// See [`ActorHandle::watch_status`].
    pub fn watch_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.0.watch_status()
    }

    /// See [`ActorHandle::current_status`].
    pub fn current_status(&self) -> ConnectionStatus {
        self.0.current_status()
    }

    /// See [`ActorHandle::clock_handle`].
    pub fn clock_handle(&self) -> crate::KernelClockHandle {
        self.0.clock_handle()
    }

    /// See [`ActorHandle::whoami`].
    pub async fn whoami(&self) -> Result<Identity, CallError> {
        self.0.whoami().await
    }

    /// The slot where the daemon installs its MIDI exchange worker.
    pub fn midi_exchange(&self) -> Arc<crate::midi_exchange::MidiExchangeSlot> {
        self.0.midi_exchange.clone()
    }

    /// Register as the audio daemon for node `config.nick` (`audio/<host>`)
    /// and serve the kernel's `kj audio` requests on `requests`. Refused
    /// unless this connection authenticated as the character of that name.
    /// Re-attached on every reconnect, and a kernel that refuses it then ends
    /// the actor in `Terminal`: a daemon must not read `Connected` while the
    /// kernel holds no node for it.
    #[tracing::instrument(skip(self, config, requests))]
    pub async fn attach_audio_node(
        &self,
        config: PeerConfig,
        requests: mpsc::Sender<AudioNodeInvocation>,
    ) -> Result<PeerAttachResult, CallError> {
        self.0
            .send(|reply| RpcCommand::Attach {
                registration: Registration::AudioNode(config, requests),
                reply,
            })
            .await
    }

    /// Commit a captured-MIDI batch onto the capture context's track; returns the score block id.
    #[tracing::instrument(skip(self, payload))]
    pub async fn commit_capture(
        &self,
        context_id: ContextId,
        mime: impl Into<String> + std::fmt::Debug,
        payload: Vec<u8>,
    ) -> Result<BlockId, CallError> {
        let mime = mime.into();
        self.call(async move |a| a.commit_capture(context_id, &mime, &payload).await).await
    }

    /// Report a profile-matched MIDI device's presence (`present = false` on unplug). Kernel-global.
    #[tracing::instrument(skip(self, ports))]
    pub async fn report_midi_presence(
        &self,
        device: impl Into<String> + std::fmt::Debug,
        present: bool,
        backend: impl Into<String> + std::fmt::Debug,
        ports: Vec<(String, String)>,
        epoch_ns: u64,
        sink_host: impl Into<String> + std::fmt::Debug,
    ) -> Result<(), CallError> {
        let device = device.into();
        let backend = backend.into();
        let sink_host = sink_host.into();
        self.call(async move |a| a.report_midi_presence(&device, present, &backend, &ports, epoch_ns, &sink_host).await).await
    }

    /// Report an audio daemon's inventory (kernel-global; `revision` orders reports per connection).
    #[tracing::instrument(skip(self, report))]
    pub async fn report_audio_inventory(
        &self,
        node: impl Into<String> + std::fmt::Debug,
        revision: u64,
        observed_epoch_ns: u64,
        report: Vec<u8>,
    ) -> Result<(), CallError> {
        let node = node.into();
        self.call(async move |a| a.report_audio_inventory(&node, revision, observed_epoch_ns, &report).await).await
    }

    /// Read an audio-allowed config or CAS file (`Audio.readAudioConfig`).
    #[tracing::instrument(skip(self))]
    pub async fn read_audio_config(
        &self,
        path: impl Into<String> + std::fmt::Debug,
    ) -> Result<Vec<u8>, CallError> {
        let path = path.into();
        self.call(async move |a| a.read_audio_config(&path).await).await
    }

    /// List and read MIDI device profiles (`Audio.listMidiProfiles`).
    #[tracing::instrument(skip(self))]
    pub async fn list_midi_profiles(&self) -> Result<Vec<(String, String)>, CallError> {
        self.call(async move |a| a.list_midi_profiles().await).await
    }

    /// Ship one observer clock reference (~2 Hz stream).
    #[tracing::instrument(skip(self))]
    pub async fn report_clock_estimate(
        &self,
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: impl Into<String> + std::fmt::Debug,
    ) -> Result<(), CallError> {
        let source = source.into();
        self.call(async move |a| a.report_clock_estimate(context_id, beat, tempo_bps, epoch_ns, &source).await).await
    }
}

// ────────────────────────────────────────────────────────────────────────────
// RpcActor (internal, !Send, runs in spawn_local)
// ────────────────────────────────────────────────────────────────────────────

/// Classify a Cap'n Proto error string as "the pipe is broken" vs "the call
/// failed but the pipe is fine." Used to decide whether an RPC error should
/// trigger a Closing transition.
fn is_disconnect_error(msg: &str) -> bool {
    // capnp::Error formats as "<kind>: <reason>". The Disconnected kind is
    // what we care about; "Peer disconnected" is the canonical wording.
    msg.contains("Disconnected") || msg.contains("disconnected")
}

/// Run a single RPC call against an EXPLICIT deadline, mapping the outcome
/// into `CallError`. On disconnect-class errors, signals `close_tx` so the
/// actor can transition to Closing.
///
/// [`run_rpc_call`] is the thin, common-case wrapper over this that supplies
/// the global [`RPC_CALL_TIMEOUT`]. This function exists so a command whose
/// RPC may reach a longer logical wait — today, a gated `shell_write` call
/// blocking on `kj::gate::run_gate` — can override the deadline without
/// touching every other command's behavior. See [`ActorHandle::call_within`] and
/// `kaijutsu_types::timeout::gate`.
async fn run_rpc_call_with_deadline<T, F>(
    fut: F,
    close_tx: &mpsc::Sender<CloseCause>,
    deadline: Duration,
) -> Result<T, CallError>
where
    F: std::future::Future<Output = Result<T, crate::RpcError>>,
{
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(classify_rpc_error(e, close_tx)),
        Err(_) => Err(CallError::Timeout(deadline)),
    }
}

/// Convert `RpcError` to `CallError`, signalling `close_tx` on disconnect.
/// Typed verdicts (`Vfs`, `Refused`) are preserved before stringification and never trigger disconnect.
fn classify_rpc_error(e: crate::RpcError, close_tx: &mpsc::Sender<CloseCause>) -> CallError {
    match e {
        crate::RpcError::Vfs { kind, path } => CallError::Vfs { kind, path },
        crate::RpcError::Refused(refusal) => CallError::Refused(refusal),
        e => {
            let msg = e.to_string();
            if is_disconnect_error(&msg) {
                // Coalesce: first close wins.
                let _ = close_tx.try_send(CloseCause::RpcError(msg.clone()));
            }
            CallError::Rpc(msg)
        }
    }
}

/// Run a single RPC call with the global per-call deadline ([`RPC_CALL_TIMEOUT`]),
/// mapping the outcome into `CallError`. On disconnect-class errors, signals
/// `close_tx` so the actor can transition to Closing.
async fn run_rpc_call<T, F>(
    fut: F,
    close_tx: &mpsc::Sender<CloseCause>,
) -> Result<T, CallError>
where
    F: std::future::Future<Output = Result<T, crate::RpcError>>,
{
    run_rpc_call_with_deadline(fut, close_tx, RPC_CALL_TIMEOUT).await
}

/// The actor that holds !Send Cap'n Proto state and runs the FSM.
struct RpcActor {
    // ── configuration ──
    config: SshConfig,
    /// Stable per-actor UUID used for subscribe dedupe and `join_context`.
    /// Set once at construction; the server keys subscriptions on
    /// `(principal, instance)`.
    instance: String,
    /// The subsystem this actor dials.
    subsystem: Subsystem,

    // ── state (updated only inside `run`) ──
    state: ActorState,
    /// Server-bound kernel ID from the most recent successful handshake.
    /// `None` until the first Connected transition; mismatch on subsequent
    /// pings triggers a hard reconnect (kernel restart detected).
    bound_kernel_id: Option<KernelId>,
    /// Context the actor will re-join on every reconnect. Set by the
    /// `JoinContext` command and persisted across reconnects.
    context_id: Option<ContextId>,
    /// When true, block-event subscriptions are scoped to `context_id` (the
    /// single context this client cares about) instead of kernel-wide. Set by
    /// single-context clients like the MCP server, whose single-threaded RPC
    /// LocalSet is starved by foreign-context event volume. The multi-context
    /// app leaves this false — it routes every context's block events by
    /// `context_id` into a per-context `DocumentCache`, so it genuinely needs
    /// kernel-wide delivery.
    scope_blocks_to_context: bool,
    /// Contexts a `scope_blocks_to_context` client watches in addition to
    /// `context_id` — a forked child context a delegated turn needs block
    /// events from, for example. Set by `WatchContexts` and persisted like
    /// `context_id`, so a reconnect restores the full watched set, not just
    /// the joined context. Ignored (the resulting filter is always empty)
    /// when `scope_blocks_to_context` is false; see
    /// `watched_filter_contexts`.
    extra_watched_contexts: BTreeSet<ContextId>,
    /// Context returned by the most recent `join_context`.
    joined_context_id: Option<ContextId>,
    /// Peer registration re-established on every reconnect (kernel PeerRegistry resets on restart).
    peer_registration: Option<Registration>,
    /// True if peer intent changed after the current handshake snapshot; replayed on Connected.
    peer_attach_pending: bool,
    /// Shared with `ActorHandle` and block-events forwarders so sink survives reconnects.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    /// Persistent sender behind `ActorHandle::ledger`; reseeded on every reconnect.
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
    /// Shared clock model; reset only when kernel ID changes.
    clock: crate::KernelClockHandle,

    /// Context change feeds by context. Intent persists across reconnects so
    /// consumers keep their receiver while wire observers are rebuilt.
    context_feeds: HashMap<ContextId, mpsc::Sender<crate::context_feed::FeedEvent>>,
    /// Bootstraps do not replay: until the snapshot lands, they belong to one link.
    context_bootstraps: HashMap<ContextId, ContextBootstrap>,

    /// Owned during `Connected`. Replaced atomically on successful handshake.
    connection: Option<Link>,
    /// Spawned during `Connected` to issue periodic pings; aborted on Closing.
    ping_task: Option<JoinHandle<()>>,
    /// Handshake task spawned during `Connecting`; the actor selects on it.
    connecting_task: Option<JoinHandle<ConnectOutcome>>,

    // ── signaling ──
    /// First-write-wins close signal. Capacity 1; senders use `try_send`.
    close_tx: mpsc::Sender<CloseCause>,
    close_rx: mpsc::Receiver<CloseCause>,
    /// Internal messages from spawned child tasks (e.g., join_context result).
    /// Unbounded so a slow loop doesn't block the spawned task.
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    internal_rx: mpsc::UnboundedReceiver<InternalMsg>,
    /// Inbound commands from `ActorHandle`.
    rx: mpsc::Receiver<ChannelCmd>,
    /// Outbound: server events.
    event_tx: broadcast::Sender<ServerEvent>,
    /// Outbound: connection status (transition stream).
    status_tx: broadcast::Sender<ConnectionStatus>,
    /// Outbound: connection status (latest-value mirror). Sent alongside
    /// `status_tx` so observers can read the current level without racing the
    /// broadcast's one-shot edges.
    status_watch_tx: watch::Sender<ConnectionStatus>,
    /// Shared with [`ActorHandle`]; bumped before each Connected transition.
    connection_epoch: Arc<AtomicU64>,
}

/// Complete one `subscribeContext` attempt and pump its observer channel into
/// the consumer's channel.
///
/// If the subscribe RPC fails or times out, emits `FeedEvent::Terminated` on
/// `sender` so the consumer recovers rather than sitting on a frozen receiver.
/// When `announce_resubscribe` is true, sends `FeedEvent::Resubscribed` after
/// the subscribe succeeds and strictly before any post-reconnect delivery.
async fn pump_context_feed(
    context_id: ContextId,
    sender: mpsc::Sender<crate::context_feed::FeedEvent>,
    announce_resubscribe: bool,
    sub_result: Result<Result<(), crate::RpcError>, tokio::time::error::Elapsed>,
    rx: mpsc::Receiver<crate::context_feed::FeedEvent>,
) {
    match sub_result {
        Ok(Ok(())) => log::debug!("Subscribed to the change feed for {context_id}"),
        Ok(Err(e)) => {
            log::warn!("Context feed subscribe failed for {context_id}: {e}");
            let _ = sender
                .send(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
                .await;
            return;
        }
        Err(_) => {
            log::warn!("Context feed subscribe timed out for {context_id}");
            let _ = sender
                .send(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
                .await;
            return;
        }
    }
    if announce_resubscribe
        && sender
            .send(crate::context_feed::FeedEvent::Resubscribed)
            .await
            .is_err()
    {
        return;
    }
    // Pump the observer's channel into the consumer's. Two channels rather
    // than one because the observer is rebuilt on every reconnect while the
    // consumer's receiver has to survive; the pump ends when either side
    // goes away.
    forward_context_feed(sender, rx).await;
}

async fn forward_context_feed(sender: mpsc::Sender<FeedEvent>, mut rx: mpsc::Receiver<FeedEvent>) {
    while let Some(event) = tokio::select! {
        _ = sender.closed() => None,
        event = rx.recv() => event,
    } {
        if sender.send(event).await.is_err() {
            break;
        }
    }
}

impl RpcActor {
    /// Snapshot peer intent for a new handshake. Any later declaration sets
    /// `peer_attach_pending` again and is replayed on the Connected edge.
    fn peer_registration_for_handshake(
        &mut self,
    ) -> Option<Registration> {
        self.peer_attach_pending = false;
        self.peer_registration.clone()
    }

    /// Take a declaration that arrived after the handshake snapshot. Taking
    /// makes replay edge-triggered: one declaration produces one attach.
    fn take_pending_peer_registration(
        &mut self,
    ) -> Option<Registration> {
        if !self.peer_attach_pending {
            return None;
        }
        self.peer_attach_pending = false;
        self.peer_registration.clone()
    }

    /// Whether the declaration waiting for this connection is an audio node's.
    fn audio_attach_is_pending(&self) -> bool {
        self.peer_attach_pending && matches!(self.peer_registration, Some(Registration::AudioNode(..)))
    }

    // One argument per independent piece of actor construction state
    // (connection config, session identity, and every channel endpoint the
    // run loop owns) — the actor's whole raison d'être is holding these
    // together, so a params struct would just be this list with a name.
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: SshConfig,
        context_id: Option<ContextId>,
        instance: String,
        scope_blocks_to_context: bool,
        subsystem: Subsystem,
        rx: mpsc::Receiver<ChannelCmd>,
        event_tx: broadcast::Sender<ServerEvent>,
        status_tx: broadcast::Sender<ConnectionStatus>,
        status_watch_tx: watch::Sender<ConnectionStatus>,
        connection_epoch: Arc<AtomicU64>,
        midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
        ledger_tx: watch::Sender<crate::ledger::LedgerState>,
        clock: crate::KernelClockHandle,
    ) -> Self {
        let (close_tx, close_rx) = mpsc::channel(1);
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            config,
            instance,
            subsystem,
            state: ActorState::Idle,
            bound_kernel_id: None,
            context_id,
            scope_blocks_to_context,
            extra_watched_contexts: BTreeSet::new(),
            joined_context_id: None,
            peer_registration: None,
            peer_attach_pending: false,
            midi_exchange,
            ledger_tx,
            clock,
            context_feeds: HashMap::new(),
            context_bootstraps: HashMap::new(),
            connection: None,
            ping_task: None,
            connecting_task: None,
            close_tx,
            close_rx,
            internal_tx,
            internal_rx,
            rx,
            event_tx,
            status_tx,
            status_watch_tx,
            connection_epoch,
        }
    }

    /// Broadcast a `ConnectionStatus` matching the current state.
    fn broadcast_state(&self) {
        let status = match &self.state {
            ActorState::Idle => ConnectionStatus::Idle,
            ActorState::Connecting { attempt, .. } => {
                ConnectionStatus::Connecting { attempt: *attempt }
            }
            ActorState::Connected { since } => ConnectionStatus::Connected {
                kernel_id: self.bound_kernel_id.expect("bound_kernel_id set on Connected"),
                context_id: self.joined_context_id,
                since_ms: since.elapsed().as_millis() as u64,
            },
            ActorState::Closing { cause, .. } => ConnectionStatus::Closing {
                cause: cause.to_error_string(),
            },
            ActorState::Cooldown {
                next_attempt,
                until,
                last_error,
            } => {
                let until_ms = system_now_ms().saturating_add(
                    until.saturating_duration_since(Instant::now()).as_millis() as u64,
                );
                ConnectionStatus::Cooldown {
                    next_attempt: *next_attempt,
                    until_ms,
                    last_error: last_error.clone(),
                }
            }
            ActorState::Suspended => ConnectionStatus::Suspended,
            ActorState::Terminal { reason } => ConnectionStatus::Terminal {
                reason: reason.clone(),
            },
        };
        // Latest-value mirror first so a watcher woken by the broadcast (or a
        // reader racing this call) can't observe a stale level.
        let _ = self.status_watch_tx.send(status.clone());
        let _ = self.status_tx.send(status);
    }

    /// Transition to `Connecting` and spawn the handshake task.
    fn start_connecting(&mut self, attempt: u32) {
        // Fresh close channel per connection generation so late RpcError
        // signals from detached tasks on a torn-down connection can never
        // abort this handshake.
        let (close_tx, close_rx) = mpsc::channel(1);
        self.close_tx = close_tx;
        self.close_rx = close_rx;

        log::info!(
            "Actor connecting to {}:{} (attempt {}, instance={})",
            self.config.host, self.config.port, attempt, self.instance
        );
        self.state = ActorState::Connecting {
            attempt,
            started_at: Instant::now(),
        };
        let peer_registration = self.peer_registration_for_handshake();
        // This handshake now owns the replay for the snapshot above. An
        // AttachPeer arriving while it runs sets this back to true, and the
        // Connected transition replays that newer intent.
        let watched = watched_filter_contexts(
            self.scope_blocks_to_context,
            self.context_id,
            &self.extra_watched_contexts,
        );
        let task = spawn_handshake(
            self.config.clone(),
            self.context_id,
            self.instance.clone(),
            watched,
            self.subsystem,
            self.event_tx.clone(),
            peer_registration,
            self.midi_exchange.clone(),
            self.ledger_tx.clone(),
        );
        self.connecting_task = Some(task);
        self.broadcast_state();
    }

    /// Transition to `Connected` with a freshly-built connection.
    fn enter_connected(&mut self, built: BuiltConnection) {
        // Cancel any leftover handshake task (it succeeded — its task handle
        // is what produced `built` — but explicitly drop the handle to free
        // the slot).
        self.connecting_task = None;

        // `bound_kernel_id` is set on first connect and preserved across drops.
        let is_reconnect = self.bound_kernel_id.is_some();

        // Reset clock model only if the kernel identity changed.
        if self.bound_kernel_id.is_some_and(|prior| prior != built.kernel_id) {
            self.clock.reset();
        }

        self.bound_kernel_id = Some(built.kernel_id);
        self.joined_context_id = built.joined_context;
        self.connection = Some(built.link.clone());
        self.state = ActorState::Connected {
            since: Instant::now(),
        };
        self.advance_connection_epoch();

        // Re-issue context feeds and emit Resubscribed so consumers refetch snapshots.
        self.resubscribe_context_feeds();

        // Replay an ordinary peer's attach that arrived while this
        // handshake was in flight. An audio node's was attached before this
        // point (`on_connect_outcome`).
        if let Some(registration) = self.take_pending_peer_registration() {
            let link = built.link.clone();
            tokio::task::spawn_local(async move {
                match tokio::time::timeout(RPC_CALL_TIMEOUT, link.attach(&registration)).await {
                    Ok(Ok(_)) => log::info!(
                        "Attached peer '{}' after connect-time declaration",
                        registration.config().nick
                    ),
                    Ok(Err(e)) => log::warn!("peer attach replay failed (non-fatal): {e}"),
                    Err(_) => log::warn!("peer attach replay timed out (non-fatal)"),
                }
            });
        }

        // Spawn the liveness pinger. It runs until aborted on Closing.
        let close_tx = self.close_tx.clone();
        let expected_kernel_id = built.kernel_id;
        let link = built.link;
        let clock = self.clock.clone();
        self.ping_task = Some(tokio::task::spawn_local(async move {
            run_ping_loop(link, expected_kernel_id, close_tx, clock).await;
        }));

        log::info!(
            "Actor connected: kernel_id={} context={:?}",
            built.kernel_id, self.joined_context_id,
        );

        if is_reconnect {
            let _ = self.event_tx.send(ServerEvent::Reconnected);
        }

        self.broadcast_state();
    }

    /// Mark a newly installed transport before observers can act on its
    /// Connected notification. Keeping this tiny transition separate makes
    /// the stale-result boundary directly testable without network I/O.
    fn advance_connection_epoch(&self) -> u64 {
        self.connection_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Transition to `Closing` from any state where a connection might be live.
    fn start_closing(&mut self, cause: CloseCause) {
        log::warn!("Actor closing connection: {}", cause.to_error_string());
        // Carry the attempt count from the state we're leaving so the next
        // backoff climbs instead of resetting. `Connected` carries 0 (a fresh
        // drop → next reconnect is attempt 1); a mid-handshake close keeps the
        // in-flight attempt; a cooldown close keeps the pending one.
        let attempt = match &self.state {
            ActorState::Connecting { attempt, .. } => *attempt,
            ActorState::Cooldown { next_attempt, .. } => *next_attempt,
            _ => 0,
        };
        self.state = ActorState::Closing {
            cause: cause.clone(),
            attempt,
        };
        self.cancel_context_bootstraps();
        // Abort and drop the live connection immediately so in-flight command
        // tasks holding client clones cannot pin the SSH socket open.
        if let Some(link) = self.connection.take() {
            link.abort();
        }
        // Abort the ping task; if it was about to fire a duplicate close,
        // that signal is now redundant.
        if let Some(task) = self.ping_task.take() {
            task.abort();
        }
        // If a stray handshake task was still alive (e.g., we got a close
        // while still Connecting), abort it.
        if let Some(task) = self.connecting_task.take() {
            task.abort();
        }
        self.broadcast_state();
    }

    /// Transition out of `Closing` to either `Cooldown` or `Terminal`.
    fn finish_closing(&mut self) {
        let ActorState::Closing { cause, attempt } =
            std::mem::replace(&mut self.state, ActorState::Idle)
        else {
            // Defensive — we should only reach finish_closing from Closing.
            log::error!("finish_closing called from non-Closing state");
            return;
        };

        if cause.is_terminal() {
            self.state = ActorState::Terminal {
                reason: cause.to_error_string(),
            };
            self.broadcast_state();
            return;
        }

        // Compute backoff. The attempt count carries over from the state we
        // closed from (captured in `start_closing`); `self.state` is now the
        // Idle placeholder, so we must use the carried value, not re-read it.
        let next_attempt = attempt.saturating_add(1).max(1);
        let backoff = backoff_for_attempt(next_attempt);
        let until = Instant::now() + backoff;
        log::info!(
            "Actor entering cooldown for {:?} before attempt {}",
            backoff, next_attempt,
        );
        self.state = ActorState::Cooldown {
            next_attempt,
            until,
            last_error: cause.to_error_string(),
        };
        self.broadcast_state();
    }

    /// React to a successful handshake.
    fn on_connect_outcome(&mut self, outcome: ConnectOutcome) {
        let attempt = match &self.state {
            ActorState::Connecting { attempt, .. } => *attempt,
            _ => {
                log::error!(
                    "on_connect_outcome from state {} — ignoring",
                    self.state.name()
                );
                return;
            }
        };
        self.connecting_task = None;
        match outcome {
            // An audio node declared since the handshake took its snapshot
            // attaches before anyone is told the connection is up. The actor
            // stays `Connecting`, inside the same total budget.
            ConnectOutcome::Ok(built) if self.audio_attach_is_pending() => {
                let registration = self.peer_registration_for_handshake();
                let event_tx = self.event_tx.clone();
                let midi_exchange = self.midi_exchange.clone();
                self.connecting_task = Some(tokio::task::spawn_local(async move {
                    if let Err(outcome) =
                        attach_on_connect(&built.link, registration.as_ref(), event_tx, midi_exchange).await
                    {
                        return outcome;
                    }
                    ConnectOutcome::Ok(built)
                }));
            }
            ConnectOutcome::Ok(built) => self.enter_connected(built),
            ConnectOutcome::Transient(msg) => {
                let next_attempt = attempt.saturating_add(1);
                let backoff = backoff_for_attempt(next_attempt);
                let until = Instant::now() + backoff;
                log::warn!(
                    "Handshake failed (transient, attempt {}): {} — next attempt in {:?}",
                    attempt, msg, backoff,
                );
                self.state = ActorState::Cooldown {
                    next_attempt,
                    until,
                    last_error: msg,
                };
                self.broadcast_state();
            }
            ConnectOutcome::Permanent(msg) => {
                log::error!("Handshake permanently failed: {}", msg);
                self.state = ActorState::Terminal { reason: msg };
                self.broadcast_state();
            }
        }
    }

    /// Reject a command with the current state's `NotReady` reason.
    ///
    /// Pure-intent subscription commands (`SubscribeContext`,
    /// `UnsubscribeContext`) are recorded/removed immediately and succeed even
    /// while `Connecting` or in `Cooldown`, so the next `Connected` edge
    /// replays them without forcing callers to race the handshake.
    fn reject_not_ready(&mut self, cmd: RpcCommand) {
        match cmd {
            RpcCommand::SubscribeContext {
                context_id,
                sender,
                reply,
            } => {
                self.cancel_context_bootstrap(context_id);
                self.context_feeds.insert(context_id, sender);
                let _ = reply.send(Ok(()));
                return;
            }
            RpcCommand::UnsubscribeContext { context_id, reply } => {
                self.unsubscribe_context_feed(context_id);
                let _ = reply.send(Ok(()));
                return;
            }
            RpcCommand::Attach { ref registration, .. } => {
                self.peer_registration = Some(registration.clone());
                self.peer_attach_pending = true;
            }
            _ => {}
        }
        let reason = match &self.state {
            ActorState::Idle => NotReadyReason::Idle,
            ActorState::Connecting { attempt, .. } => NotReadyReason::Connecting {
                attempt: *attempt,
            },
            ActorState::Cooldown {
                until, last_error, ..
            } => NotReadyReason::Cooldown {
                until_ms: system_now_ms().saturating_add(
                    until.saturating_duration_since(Instant::now()).as_millis() as u64,
                ),
                last_error: last_error.clone(),
            },
            ActorState::Closing { .. } => NotReadyReason::Closing,
            ActorState::Suspended => NotReadyReason::Suspended,
            _ => {
                // Caller should not have reached reject_not_ready in
                // Connected/Terminal; if they did, surface as Rpc error.
                cmd.reply_err(CallError::Rpc(format!(
                    "internal: reject from state {}",
                    self.state.name()
                )));
                return;
            }
        };
        cmd.reply_err(CallError::NotReady(reason));
    }

    /// Reject a command with the Terminal reason.
    fn reject_terminal(&self, cmd: RpcCommand) {
        if let ActorState::Terminal { reason } = &self.state {
            cmd.reply_err(CallError::PermanentlyFailed(reason.clone()));
        } else {
            cmd.reply_err(CallError::Rpc("internal: reject_terminal off-state".into()));
        }
    }

    /// Dispatch a command in `Connected`.
    ///
    /// Every command — including `JoinContext` — is spawned as a child task
    /// so the actor loop can keep reacting to close signals while the call
    /// is in flight. `JoinContext` signals back via `internal_tx` so the
    /// loop can update the cached `context_id` without holding `&mut self`
    /// across an await.
    fn dispatch(
        &mut self,
        cmd: RpcCommand,
        close_tx: mpsc::Sender<CloseCause>,
        span: tracing::Span,
    ) {
        let link = self
            .connection
            .clone()
            .expect("dispatch called without Connected connection");

        match cmd {
            RpcCommand::JoinContext { context_id, reply } => {
                let Some(kernel) = link.ui_kernel().cloned() else {
                    let _ = reply.send(Err(wrong_subsystem()));
                    return;
                };
                let instance = self.instance.clone();
                let internal_tx = self.internal_tx.clone();
                tokio::task::spawn_local(
                    async move {
                        let result =
                            run_rpc_call(kernel.join_context(context_id, &instance), &close_tx)
                                .await;
                        if result.is_ok() {
                            // Best-effort: if the actor is shutting down,
                            // the channel is closed and the state update
                            // doesn't matter anyway.
                            let _ = internal_tx.send(InternalMsg::JoinedContext(context_id));
                        }
                        let _ = reply.send(result);
                    }
                    .instrument(span),
                );
            }
            RpcCommand::SubscribeContext {
                context_id,
                sender,
                reply,
            } => {
                // Recorded as intent first, issued second: a subscribe that
                // arrives while disconnected is not an error, it is a feed that
                // starts at the next Connected edge. Re-subscribing an already
                // followed context replaces its sender rather than stacking a
                // second pump onto the same feed.
                self.cancel_context_bootstrap(context_id);
                self.context_feeds.insert(context_id, sender.clone());
                self.issue_context_feed(context_id, sender, false);
                let _ = reply.send(Ok(()));
            }
            RpcCommand::HydrateContext { context_id, sender, reply } => {
                self.start_context_bootstrap(context_id, sender, reply, &link, close_tx, span);
            }
            RpcCommand::UnsubscribeContext { context_id, reply } => {
                self.unsubscribe_context_feed(context_id);
                let _ = reply.send(Ok(()));
            }
            RpcCommand::ResubscribeBlocks { reply } => {
                // Inline: uses the live connection's kernel via the actor's
                // own scoped re-subscribe helper. Fire-and-forget on the wire;
                // we ack the caller immediately (the subscription replaces the
                // prior one on the server by (principal, instance)).
                self.resubscribe_blocks();
                let _ = reply.send(Ok(()));
            }
            RpcCommand::WatchContexts { add, remove, reply } => {
                for ctx in remove {
                    self.extra_watched_contexts.remove(&ctx);
                }
                for ctx in add {
                    self.extra_watched_contexts.insert(ctx);
                }
                let watched = watched_filter_contexts(
                    self.scope_blocks_to_context,
                    self.context_id,
                    &self.extra_watched_contexts,
                );
                // Re-issuing carries the same `instance`, so the server
                // replaces the prior subscription for this (principal,
                // instance) instead of stacking one — that is what makes
                // re-issuing on every watch-set change safe.
                self.resubscribe_blocks();
                let _ = reply.send(Ok(watched));
            }
            RpcCommand::Attach { registration, reply } => {
                // Remembered first, so the actor re-attaches on every reconnect.
                self.peer_registration = Some(registration.clone());
                self.peer_attach_pending = false;
                let event_tx = self.event_tx.clone();
                let midi_exchange = self.midi_exchange.clone();
                tokio::task::spawn_local(
                    async move {
                        let result = async {
                            let attached = run_rpc_call(link.attach(&registration), &close_tx).await?;
                            if let Link::Audio { audio, .. } = &link {
                                run_rpc_call_with_deadline(
                                    subscribe_audio(audio, &registration.config().instance, event_tx, midi_exchange),
                                    &close_tx,
                                    SUBSCRIBE_TIMEOUT,
                                )
                                .await?;
                            }
                            Ok(attached)
                        }
                        .await;
                        let _ = reply.send(result);
                    }
                    .instrument(span),
                );
            }
            RpcCommand::Whoami { reply } => {
                tokio::task::spawn_local(
                    async move {
                        let _ = reply.send(run_rpc_call(link.whoami(), &close_tx).await);
                    }
                    .instrument(span),
                );
            }
            RpcCommand::Call(call) => {
                let running = call(match link {
                    Link::Ui { kernel, .. } => Ok((kernel, close_tx)),
                    Link::Audio { .. } => Err(wrong_subsystem()),
                });
                running.map(tokio::task::spawn_local);
            }
            RpcCommand::AudioCall(call) => {
                let running = call(match link {
                    Link::Audio { audio, .. } => Ok((audio, close_tx)),
                    Link::Ui { .. } => Err(wrong_subsystem()),
                });
                running.map(tokio::task::spawn_local);
            }
            // Handled before dispatch by `handle_lifecycle_command`.
            cmd @ (RpcCommand::Suspend { .. }
            | RpcCommand::Resume { .. }
            | RpcCommand::ReconnectNow { .. }) => {
                cmd.reply_err(CallError::Rpc("internal: lifecycle command reached dispatch".into()));
            }
        }
    }

    /// Apply an internal state-update message from a spawned child task.
    fn apply_internal(&mut self, msg: InternalMsg) {
        match msg {
            InternalMsg::JoinedContext(ctx) => {
                self.context_id = Some(ctx);
                self.joined_context_id = Some(ctx);
                // For single-context clients, re-scope block events to this
                // context now that we know it. The initial subscription (made
                // at connect, before any context existed) is kernel-wide;
                // leaving it unscoped floods the client with every other
                // context's block events. The re-subscribe carries the same
                // `instance`, so the server replaces the unscoped subscription
                // rather than stacking. Multi-context clients (the app) skip
                // this — they need kernel-wide delivery.
                if self.scope_blocks_to_context {
                    self.resubscribe_blocks();
                }
                self.broadcast_state();
            }
            InternalMsg::ContextHydrated { context_id, sender, result } => {
                if !self.context_bootstraps.get(&context_id).is_some_and(|pending| pending.sender.same_channel(&sender)) {
                    return;
                }
                let pending = self.context_bootstraps.remove(&context_id).expect("matching bootstrap");
                match result {
                    Ok((mirror, observer_rx)) => {
                        if pending.reply.send(Ok(mirror)).is_ok() && !sender.is_closed() {
                            self.context_feeds.insert(context_id, sender.clone());
                            tokio::task::spawn_local(forward_context_feed(sender, observer_rx));
                        }
                    }
                    Err(error) => { let _ = pending.reply.send(Err(error)); }
                }
            }
        }
    }

    fn start_context_bootstrap(
        &mut self,
        context_id: ContextId,
        sender: mpsc::Sender<FeedEvent>,
        reply: oneshot::Sender<Result<ContextMirror, HydrateError>>,
        link: &Link,
        close_tx: mpsc::Sender<CloseCause>,
        span: tracing::Span,
    ) {
        let Some(kernel) = link.ui_kernel().cloned() else {
            let _ = reply.send(Err(HydrateError::Subscribe(wrong_subsystem())));
            return;
        };
        if sender.is_closed() {
            return;
        }
        self.cancel_context_bootstrap(context_id);
        let (cancel, canceled) = oneshot::channel();
        self.context_bootstraps.insert(context_id, ContextBootstrap {
            sender: sender.clone(), reply, _cancel_on_drop: cancel,
        });
        let internal_tx = self.internal_tx.clone();
        tokio::task::spawn_local(async move {
            let bootstrap = async {
                let (observer, observer_rx) = crate::context_feed::context_feed_channel(CONTEXT_FEED_QUEUE);
                run_rpc_call_with_deadline(kernel.subscribe_context(context_id, observer), &close_tx, SUBSCRIBE_TIMEOUT)
                    .await.map_err(HydrateError::Subscribe)?;
                let (blocks, version) = run_rpc_call(kernel.get_blocks_versioned(context_id, &BlockQuery::All), &close_tx)
                    .await.map_err(HydrateError::Snapshot)?;
                let mut mirror = ContextMirror::new(context_id);
                mirror.apply_snapshot(blocks, version)?;
                Ok((mirror, observer_rx))
            };
            let result = tokio::select! {
                biased;
                _ = canceled => return,
                _ = sender.closed() => Err(HydrateError::Subscribe(CallError::Shutdown)),
                result = bootstrap => result,
            };
            let _ = internal_tx.send(InternalMsg::ContextHydrated { context_id, sender, result });
        }.instrument(span));
    }

    fn cancel_context_bootstrap(&mut self, context_id: ContextId) {
        if let Some(pending) = self.context_bootstraps.remove(&context_id) {
            pending.cancel();
        }
    }

    fn cancel_context_bootstraps(&mut self) {
        for (_, pending) in self.context_bootstraps.drain() {
            pending.cancel();
        }
    }

    /// Issue one context feed's `subscribeContext` on the live connection.
    ///
    /// Subscribe runs before announcing `Resubscribed` (and before pumping any
    /// deliveries into `sender`), so a consumer never receives post-reconnect
    /// deltas ahead of `Resubscribed` and never receives a bogus `Resubscribed`
    /// for a subscribe that failed. If the RPC fails or times out, we emit
    /// `FeedEvent::Terminated` so the consumer recovers instead of sitting on a
    /// frozen receiver.
    ///
    /// No-op without a UI connection — the intent stays in `context_feeds` and is
    /// replayed on the Connected edge.
    fn issue_context_feed(
        &self,
        context_id: ContextId,
        sender: mpsc::Sender<crate::context_feed::FeedEvent>,
        announce_resubscribe: bool,
    ) {
        let Some(kernel) = self.connection.as_ref().and_then(Link::ui_kernel).cloned() else {
            return;
        };
        tokio::task::spawn_local(async move {
            let (observer, rx) = crate::context_feed::context_feed_channel(CONTEXT_FEED_QUEUE);
            let sub_result = tokio::time::timeout(
                SUBSCRIBE_TIMEOUT,
                kernel.subscribe_context(context_id, observer),
            )
            .await;
            pump_context_feed(context_id, sender, announce_resubscribe, sub_result, rx).await;
        });
    }

    /// Re-issue every context feed on a new connection, telling each consumer
    /// to rehydrate first. A feed whose receiver was dropped has no consumer
    /// to tell and leaves the table instead.
    fn resubscribe_context_feeds(&mut self) {
        self.context_feeds.retain(|_, sender| !sender.is_closed());
        for (context_id, sender) in &self.context_feeds {
            self.issue_context_feed(*context_id, sender.clone(), true);
        }
    }

    /// Drop one context's feed intent (`RpcCommand::UnsubscribeContext`).
    ///
    /// Remove an in-flight bootstrap too, so a late result cannot install
    /// it again. An existing pump stops when its consumer drops the receiver.
    fn unsubscribe_context_feed(&mut self, context_id: ContextId) {
        self.cancel_context_bootstrap(context_id);
        self.context_feeds.remove(&context_id);
    }

    /// (Re)issue the block-events subscription scoped to `watched_filter_contexts`,
    /// replacing any prior subscription on `(principal, instance)`. Best-effort.
    fn resubscribe_blocks(&self) {
        let Some(kernel) = self.connection.as_ref().and_then(Link::ui_kernel).cloned() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let instance = self.instance.clone();
        let contexts = watched_filter_contexts(
            self.scope_blocks_to_context,
            self.context_id,
            &self.extra_watched_contexts,
        );
        tokio::task::spawn_local(async move {
            let (block_client, filter) =
                block_events_client_and_filter(&event_tx, contexts);
            match tokio::time::timeout(
                SUBSCRIBE_TIMEOUT,
                kernel.subscribe_blocks_filtered(block_client, &filter, &instance),
            )
            .await
            {
                Ok(Ok(())) => {
                    log::debug!(
                        "Re-subscribed block events scoped to {:?}",
                        filter.context_ids
                    )
                }
                Ok(Err(e)) => log::warn!("Block re-subscribe failed (non-fatal): {e}"),
                Err(_) => log::warn!("Block re-subscribe timed out (non-fatal)"),
            }
        });
    }

    /// Tear down any live transport/handshake and park cleanly in `Suspended`.
    fn enter_suspended(&mut self) {
        if let Some(link) = self.connection.take() {
            link.abort();
        }
        self.abort_background_tasks();
        let (close_tx, close_rx) = mpsc::channel(1);
        self.close_tx = close_tx;
        self.close_rx = close_rx;
        if !matches!(self.state, ActorState::Suspended) {
            log::info!("Actor suspended");
            self.state = ActorState::Suspended;
            self.broadcast_state();
        }
    }

    /// Handle explicit mobile lifecycle commands (`Suspend`, `Resume`,
    /// `ReconnectNow`) inline from any non-terminal state. Returns `Some(cmd)`
    /// for all other commands so the caller can dispatch or reject them.
    fn handle_lifecycle_command(&mut self, cmd: RpcCommand) -> Option<RpcCommand> {
        match cmd {
            RpcCommand::Suspend { reply } => {
                self.enter_suspended();
                let _ = reply.send(Ok(()));
                None
            }
            RpcCommand::Resume { reply } => {
                match &self.state {
                    ActorState::Suspended | ActorState::Cooldown { .. } | ActorState::Idle => {
                        self.start_connecting(1);
                    }
                    ActorState::Connecting { .. } | ActorState::Connected { .. } => {}
                    ActorState::Closing { .. } | ActorState::Terminal { .. } => {}
                }
                let _ = reply.send(Ok(()));
                None
            }
            RpcCommand::ReconnectNow { reply } => {
                if let Some(link) = self.connection.take() {
                    link.abort();
                }
                self.abort_background_tasks();
                self.start_connecting(1);
                let _ = reply.send(Ok(()));
                None
            }
            other => Some(other),
        }
    }

    /// Cancel work bound to a transport being discarded.
    fn abort_background_tasks(&mut self) {
        self.cancel_context_bootstraps();
        if let Some(t) = self.ping_task.take() {
            t.abort();
        }
        if let Some(t) = self.connecting_task.take() {
            t.abort();
        }
    }

    /// Main FSM loop.
    async fn run(mut self) {
        self.broadcast_state();

        loop {
            // Trace state transitions at debug level so reconnect dynamics
            // are visible in normal logs without enabling trace.
            log::debug!("actor state: {}", self.state.name());

            match &self.state {
                ActorState::Idle => {
                    // Eager connect on startup; Idle is transient.
                    self.start_connecting(1);
                }

                ActorState::Cooldown { until, .. } => {
                    let next_attempt = match self.state {
                        ActorState::Cooldown { next_attempt, .. } => next_attempt,
                        _ => unreachable!(),
                    };
                    let sleep = tokio::time::sleep_until((*until).into());
                    tokio::pin!(sleep);
                    tokio::select! {
                        cmd = self.rx.recv() => {
                            let Some(envelope) = cmd else {
                                self.start_closing(CloseCause::Shutdown);
                                continue;
                            };
                            if let Some(cmd) = self.handle_lifecycle_command(envelope.command) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        _ = &mut sleep => {
                            self.start_connecting(next_attempt);
                        }
                    }
                }

                ActorState::Connecting { started_at, attempt } => {
                    let started_at = *started_at;
                    let attempt = *attempt;
                    let total_deadline =
                        tokio::time::Instant::from_std(started_at + CONNECT_TOTAL_BUDGET);
                    let total_sleep = tokio::time::sleep_until(total_deadline);
                    tokio::pin!(total_sleep);

                    let task = self
                        .connecting_task
                        .as_mut()
                        .expect("connecting_task set in Connecting");

                    enum ConnStep {
                        Reject(RpcCommand),
                        Shutdown,
                        Close(CloseCause),
                        Outcome(ConnectOutcome),
                        TotalBudget,
                    }
                    let step = tokio::select! {
                        cmd = self.rx.recv() => {
                            match cmd {
                                Some(c) => ConnStep::Reject(c.command),
                                None => ConnStep::Shutdown,
                            }
                        }
                        cause = self.close_rx.recv() => {
                            ConnStep::Close(cause.unwrap_or(CloseCause::Shutdown))
                        }
                        outcome = task => {
                            match outcome {
                                Ok(o) => ConnStep::Outcome(o),
                                Err(join_err) => ConnStep::Outcome(
                                    ConnectOutcome::Transient(format!(
                                        "handshake task: {}", join_err
                                    ))
                                ),
                            }
                        }
                        _ = &mut total_sleep => ConnStep::TotalBudget,
                    };
                    match step {
                        ConnStep::Reject(cmd) => {
                            if let Some(cmd) = self.handle_lifecycle_command(cmd) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        ConnStep::Shutdown => self.start_closing(CloseCause::Shutdown),
                        ConnStep::Close(cause) => self.start_closing(cause),
                        ConnStep::Outcome(o) => self.on_connect_outcome(o),
                        ConnStep::TotalBudget => {
                            log::warn!(
                                "Connect exceeded total budget {:?}; forcing cooldown",
                                CONNECT_TOTAL_BUDGET,
                            );
                            if let Some(t) = self.connecting_task.take() {
                                t.abort();
                            }
                            let next_attempt = attempt.saturating_add(1);
                            let backoff = backoff_for_attempt(next_attempt);
                            let until = Instant::now() + backoff;
                            self.state = ActorState::Cooldown {
                                next_attempt,
                                until,
                                last_error: format!(
                                    "connect exceeded total budget ({:?})",
                                    CONNECT_TOTAL_BUDGET
                                ),
                            };
                            self.broadcast_state();
                        }
                    }
                }

                ActorState::Connected { .. } => {
                    let close_tx = self.close_tx.clone();
                    tokio::select! {
                        // `biased` orders the branches deterministically:
                        // close > internal state updates > new commands.
                        // Without bias, a steady stream of commands could
                        // starve the close branch — i.e., we'd never notice
                        // the ping task signalled disconnect.
                        biased;
                        cause = self.close_rx.recv() => {
                            self.start_closing(cause.unwrap_or(CloseCause::Shutdown));
                        }
                        msg = self.internal_rx.recv() => {
                            if let Some(m) = msg {
                                self.apply_internal(m);
                            }
                        }
                        cmd = self.rx.recv() => {
                            match cmd {
                                Some(ChannelCmd { command, span }) => {
                                    if let Some(command) = self.handle_lifecycle_command(command) {
                                        self.dispatch(command, close_tx, span);
                                    }
                                }
                                None => self.start_closing(CloseCause::Shutdown),
                            }
                        }
                    }
                }

                ActorState::Closing { .. } => {
                    // Connection already dropped in start_closing; nothing
                    // else to await here. Transition immediately.
                    self.finish_closing();
                }

                ActorState::Suspended => {
                    match self.rx.recv().await {
                        Some(envelope) => {
                            if let Some(cmd) = self.handle_lifecycle_command(envelope.command) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        None => self.start_closing(CloseCause::Shutdown),
                    }
                }

                ActorState::Terminal { .. } => {
                    // Absorbing state. Reject all incoming commands.
                    tokio::select! {
                        cmd = self.rx.recv() => {
                            let Some(envelope) = cmd else {
                                // mpsc closed — done.
                                break;
                            };
                            self.reject_terminal(envelope.command);
                        }
                    }
                }
            }
        }

        self.abort_background_tasks();
        log::debug!("Actor shutting down: loop exited");
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Handshake task
// ────────────────────────────────────────────────────────────────────────────

/// The set of contexts a block-events subscription should filter to, given
/// the actor's scoping policy, its joined context, and any extra contexts a
/// caller has asked to watch on top of it (`ActorHandle::watch_contexts` —
/// e.g. a forked child context a delegated turn needs events from).
///
/// A kernel-wide client (`scope_blocks_to_context == false`) always gets an
/// empty result: empty is the wire's "unconstrained" filter, and no extra
/// watch can narrow delivery for a client that already gets everything. A
/// scoped client's result is `joined` (when set) plus every id in `extra`,
/// deduplicated and in a stable (sorted) order — stable so the log line and
/// the wire filter don't jitter between equivalent calls.
fn watched_filter_contexts(
    scope_blocks_to_context: bool,
    joined: Option<ContextId>,
    extra: &BTreeSet<ContextId>,
) -> Vec<ContextId> {
    if !scope_blocks_to_context {
        return Vec::new();
    }
    let mut watched = extra.clone();
    if let Some(ctx) = joined {
        watched.insert(ctx);
    }
    watched.into_iter().collect()
}

/// Spawn the connect-handshake task. Returns a JoinHandle the actor can
/// select on. The task runs each step with its own per-phase deadline so
/// the failure mode names the slow phase.
#[allow(clippy::too_many_arguments)] // the handshake's inputs, one per subscription it re-establishes
fn spawn_handshake(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    watched: Vec<ContextId>,
    subsystem: Subsystem,
    event_tx: broadcast::Sender<ServerEvent>,
    peer_registration: Option<Registration>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
) -> JoinHandle<ConnectOutcome> {
    tokio::task::spawn_local(async move {
        connect_handshake(
            config,
            context_id,
            instance,
            watched,
            subsystem,
            event_tx,
            peer_registration,
            midi_exchange,
            ledger_tx,
        )
        .await
    })
}

/// Build the block-events callback client + filter (empty filter = kernel-wide).
fn block_events_client_and_filter(
    event_tx: &broadcast::Sender<ServerEvent>,
    contexts: Vec<ContextId>,
) -> (
    crate::ui_capnp::block_events::Client,
    kaijutsu_types::BlockEventFilter,
) {
    let block_fwd = BlockEventsForwarder {
        event_tx: event_tx.clone(),
        last_ordered_seq: std::sync::atomic::AtomicU64::new(0),
        closed: std::sync::atomic::AtomicBool::new(false),
        dropped_since_closed: std::sync::atomic::AtomicU64::new(0),
    };
    let block_client: crate::ui_capnp::block_events::Client =
        capnp_rpc::new_client(block_fwd);
    let filter = if contexts.is_empty() {
        kaijutsu_types::BlockEventFilter::default()
    } else {
        kaijutsu_types::BlockEventFilter {
            context_ids: contexts,
            ..Default::default()
        }
    };
    (block_client, filter)
}

/// True when `e` is the kernel's own answer to an attach, as opposed to a
/// connection that failed before it answered.
///
/// capnp-rpc prefixes an exception sent by the other side with
/// `remote exception: `. A local transport failure can carry the same `Failed`
/// kind without the prefix, so the kind alone cannot tell them apart.
fn is_attach_refusal(e: &crate::RpcError) -> bool {
    match e {
        crate::RpcError::Capnp(e) => {
            matches!(e.kind, capnp::ErrorKind::Failed | capnp::ErrorKind::Unimplemented)
                && e.extra().starts_with("remote exception: ")
        }
        crate::RpcError::Other(_)
        | crate::RpcError::ServerError(_)
        | crate::RpcError::Refused(_)
        | crate::RpcError::Vfs { .. }
        | crate::RpcError::SubsystemRefused { .. } => true,
        crate::RpcError::NotInSchema(_)
        | crate::RpcError::Utf8(_)
        | crate::RpcError::NotConnected
        | crate::RpcError::CapabilityLost => false,
    }
}

/// An internal command that does not fit this actor's connection. The public
/// handles offer only the calls their own subsystem serves.
fn wrong_subsystem() -> CallError {
    CallError::Rpc("internal: call for a subsystem this actor does not dial".into())
}

/// Subscribe to the audio events that reach a daemon as [`ServerEvent`]s, and
/// to the MIDI exchange its worker serves.
async fn subscribe_audio(
    audio: &AudioHandle,
    instance: &str,
    event_tx: broadcast::Sender<ServerEvent>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
) -> Result<(), crate::RpcError> {
    let callback = crate::subscriptions::audio_events_client(event_tx, midi_exchange);
    audio.subscribe_audio_events(callback, instance).await
}

/// Attach the remembered registration on a connection being built.
///
/// An audio node is the daemon's whole purpose, so the connection counts only
/// with the node on it and its events subscribed: a refusal is `Permanent`,
/// and a lost or unanswered call is `Transient` and dials again. Ordinary
/// presence is best-effort.
async fn attach_on_connect(
    link: &Link,
    registration: Option<&Registration>,
    event_tx: broadcast::Sender<ServerEvent>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
) -> Result<(), ConnectOutcome> {
    let Some(registration) = registration else {
        return Ok(());
    };
    let nick = &registration.config().nick;
    let attach = async {
        link.attach(registration).await?;
        if let Link::Audio { audio, .. } = link {
            subscribe_audio(audio, &registration.config().instance, event_tx, midi_exchange).await?;
        }
        Ok(())
    };
    let (error, refused) = match tokio::time::timeout(RPC_CALL_TIMEOUT, attach).await {
        Ok(Ok(())) => {
            log::info!("Attached '{nick}' on connect");
            return Ok(());
        }
        Ok(Err(e)) => (crate::RpcError::to_string(&e), is_attach_refusal(&e)),
        Err(_) => (format!("no answer within {RPC_CALL_TIMEOUT:?}"), false),
    };
    match registration {
        Registration::Peer(_) => {
            log::warn!("peer re-attach failed (non-fatal): {error}");
            Ok(())
        }
        Registration::AudioNode(..) if refused => Err(ConnectOutcome::Permanent(format!(
            "the kernel refused audio node '{nick}': {error}"
        ))),
        Registration::AudioNode(..) => {
            Err(ConnectOutcome::Transient(format!("attach audio node '{nick}': {error}")))
        }
    }
}

/// Make the subscriptions a connection cannot do without. `Err` is how the
/// handshake ends.
async fn subscribe_mandatory(
    kernel: &KernelHandle,
    block_client: crate::ui_capnp::block_events::Client,
    filter: &kaijutsu_types::BlockEventFilter,
    instance: &str,
    editor_client: crate::ui_capnp::editor_events::Client,
    turn_client: crate::ui_capnp::turn_events::Client,
) -> Result<(), ConnectOutcome> {
    // `try_join!` short-circuits: if any subscription fails, the others are
    // cancelled and we return immediately. `futures::future::join` would wait
    // for all, eating budget for nothing.
    let subscribe_all = async {
        tokio::try_join!(
            mandatory_subscription(
                "subscribeBlocksFiltered",
                kernel.subscribe_blocks_filtered(block_client, filter, instance),
            ),
            mandatory_subscription("subscribeEditor", kernel.subscribe_editor(editor_client)),
            mandatory_subscription("subscribeTurnEvents", kernel.subscribe_turn_events(turn_client)),
        )
        .map(|_| ())
    };

    tokio::time::timeout(SUBSCRIBE_TIMEOUT, subscribe_all)
        .await
        .unwrap_or_else(|_| {
            Err(ConnectOutcome::Transient(format!(
                "subscribe exceeded {SUBSCRIBE_TIMEOUT:?}"
            )))
        })
}

/// A kernel without the method will not gain it by being dialed again, so
/// `Unimplemented` is permanent. Every other failure is retried.
async fn mandatory_subscription(
    method: &str,
    call: impl std::future::Future<Output = Result<(), crate::RpcError>>,
) -> Result<(), ConnectOutcome> {
    call.await.map_err(|error| match &error {
        crate::RpcError::Capnp(e) if e.kind == capnp::ErrorKind::Unimplemented => {
            ConnectOutcome::Permanent(format!(
                "the kernel does not implement {method}, which this client requires; \
                 deploy both from the same revision"
            ))
        }
        _ => ConnectOutcome::Transient(format!("{method}: {error}")),
    })
}

/// Open the SSH channel and bind its world, each phase under its own deadline.
async fn dial_and_bind<C, B>(
    dial: impl std::future::Future<Output = Result<C, ConnectError>>,
    bind: impl AsyncFnOnce(&C) -> Result<B, crate::RpcError>,
) -> Result<(C, B), ConnectOutcome> {
    let client = match tokio::time::timeout(SSH_DIAL_TIMEOUT, dial).await {
        Ok(Ok(client)) => client,
        Ok(Err(ConnectError::Ssh(e))) if e.is_permanent() => {
            return Err(ConnectOutcome::Permanent(format!("ssh: {e}")));
        }
        Ok(Err(e)) => return Err(ConnectOutcome::Transient(format!("ssh: {e}"))),
        Err(_) => {
            return Err(ConnectOutcome::Transient(format!("ssh dial exceeded {SSH_DIAL_TIMEOUT:?}")));
        }
    };
    match tokio::time::timeout(RPC_BIND_KERNEL_TIMEOUT, bind(&client)).await {
        Ok(Ok(bound)) => Ok((client, bound)),
        Ok(Err(e)) => {
            // The kernel's own refusal (another protocol major, corrupt state)
            // will not change by dialing again.
            let msg = format!("bind: {e}");
            Err(if is_disconnect_error(&msg) {
                ConnectOutcome::Transient(msg)
            } else {
                ConnectOutcome::Permanent(msg)
            })
        }
        Err(_) => Err(ConnectOutcome::Transient(format!("bind exceeded {RPC_BIND_KERNEL_TIMEOUT:?}"))),
    }
}

#[allow(clippy::too_many_arguments)] // mirrors spawn_handshake's parameter list exactly
async fn connect_handshake(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    watched: Vec<ContextId>,
    subsystem: Subsystem,
    event_tx: broadcast::Sender<ServerEvent>,
    peer_registration: Option<Registration>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
) -> ConnectOutcome {
    if subsystem == Subsystem::Audio {
        let (client, (audio, kernel_id)) = match dial_and_bind(
            crate::connect_ssh_audio(config),
            async |client: &AudioClient| client.bind_audio().await,
        )
        .await
        {
            Ok(bound) => bound,
            Err(outcome) => return outcome,
        };
        let link = Link::Audio { client, audio };
        // Without a node the daemon has nothing to serve yet; its attach
        // subscribes to the events.
        if let Err(outcome) =
            attach_on_connect(&link, peer_registration.as_ref(), event_tx, midi_exchange).await
        {
            return outcome;
        }
        return ConnectOutcome::Ok(BuiltConnection { link, kernel_id, joined_context: None });
    }

    // 1. SSH dial, auth and channel open. 2. bind_kernel, the capability handout.
    let (client, (kernel, kernel_id)) =
        match dial_and_bind(connect_ssh(config), async |client: &RpcClient| client.bind_kernel().await).await {
            Ok(bound) => bound,
            Err(outcome) => return outcome,
        };

    // 3. join_context if a context was specified. Optional.
    let joined_context = if let Some(ctx) = context_id {
        match tokio::time::timeout(
            RPC_JOIN_CONTEXT_TIMEOUT,
            kernel.join_context(ctx, &instance),
        )
        .await
        {
            Ok(Ok(c)) => Some(c),
            Ok(Err(e)) => {
                // join_context returns an application error when the context
                // does not exist (e.g., kernel restart with a fresh db, or
                // the context was deleted). Looping on that produces an
                // infinite reconnect — surface as Permanent so the actor
                // settles in Terminal. Disconnect errors stay Transient.
                let msg = format!("join_context: {e}");
                return if is_disconnect_error(&msg) {
                    ConnectOutcome::Transient(msg)
                } else {
                    ConnectOutcome::Permanent(msg)
                };
            }
            Err(_) => {
                return ConnectOutcome::Transient(format!(
                    "join_context exceeded {:?}",
                    RPC_JOIN_CONTEXT_TIMEOUT
                ));
            }
        }
    } else {
        None
    };

    // 3.5. Re-attach the remembered registration (the kernel's roster resets
    //      on restart).
    let link = Link::Ui { client, kernel: kernel.clone() };
    if let Err(outcome) =
        attach_on_connect(&link, peer_registration.as_ref(), event_tx.clone(), midi_exchange).await
    {
        return outcome;
    }

    // 3.6. Reseed the open asks and subscribe to the ledger push from the
    //      generation the listing was read at, so nothing between the two
    //      is lost. BEST-EFFORT: a failure leaves the state unsynced and
    //      must not abort an otherwise-healthy handshake.
    {
        ledger_tx.send_modify(|state| state.synced = false);
        match tokio::time::timeout(RPC_CALL_TIMEOUT, kernel.list_asks(&kaijutsu_types::AskFilter::default())).await {
            Ok(Ok(listing)) => {
                let generation = listing.generation;
                ledger_tx.send_replace(crate::ledger::LedgerState::from_listing(generation, listing.asks));
                let sink = ledger_tx.clone();
                let ledger_client: crate::control_capnp::ledger_events::Client =
                    capnp_rpc::new_client(LedgerEventsForwarder {
                        on_push: Box::new(move |push| sink.send_modify(|state| state.apply(&push))),
                    });
                match tokio::time::timeout(RPC_CALL_TIMEOUT, kernel.subscribe_ledger_events(ledger_client, generation)).await {
                    Ok(Ok(())) => log::info!("Subscribed ledger push from generation {generation}"),
                    Ok(Err(e)) => {
                        log::warn!("ledger push subscribe failed (non-fatal): {e}");
                        ledger_tx.send_modify(|state| state.synced = false);
                    }
                    Err(_) => {
                        log::warn!("ledger push subscribe timed out (non-fatal)");
                        ledger_tx.send_modify(|state| state.synced = false);
                    }
                }
            }
            Ok(Err(e)) => log::warn!("ledger listing failed (non-fatal): {e}"),
            Err(_) => log::warn!("ledger listing timed out (non-fatal)"),
        }
    }

    // 4. Subscribe to block, editor, and turn events in parallel.
    //    `watched` is precomputed before the handshake; `JoinedContext` re-scopes if needed.
    let (block_client, filter) =
        block_events_client_and_filter(&event_tx, watched);

    // Editor push events ride the same shared `event_tx` ServerEvent broadcast,
    // so `EditorStateChanged`/`EditorClosed` reach the app via the same stream
    // the renderer drains. The editor subscription is kernel-wide (session ids
    // are global; no per-context filter).
    let editor_fwd = EditorEventsForwarder {
        event_tx: event_tx.clone(),
    };
    let editor_client: crate::ui_capnp::editor_events::Client =
        capnp_rpc::new_client(editor_fwd);

    // Turn outcomes ride the same shared `event_tx`, alongside the editor and
    // block streams. Kernel-wide for the same reason the editor channel is: the
    // event names its own context. Part of the MANDATORY subscription set, not
    // an opt-in like the VFS digest — knowing a turn ended is not decorative,
    // and a client that entered Connected without it would be back to guessing
    // completion from block-status polling.
    let turn_fwd = TurnEventsForwarder {
        event_tx: event_tx.clone(),
    };
    let turn_client: crate::ui_capnp::turn_events::Client =
        capnp_rpc::new_client(turn_fwd);

    if let Err(outcome) =
        subscribe_mandatory(&kernel, block_client, &filter, &instance, editor_client, turn_client).await
    {
        return outcome;
    }

    ConnectOutcome::Ok(BuiltConnection {
        link,
        kernel_id,
        joined_context,
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Liveness pinger
// ────────────────────────────────────────────────────────────────────────────

/// Round trips in the connect-time burst. Four samples get a node inside its
/// own uncertainty within a second of connecting, instead of waiting out
/// three 30 s liveness intervals before it can age a stamp.
const CLOCK_BURST_PINGS: usize = 4;

/// Gap between the burst's round trips — long enough that each one sees a
/// different queue state, short enough that the whole burst finishes inside
/// the first second.
const CLOCK_BURST_GAP: Duration = Duration::from_millis(250);

/// Run ping forever until aborted or ping fails (signals `close_tx`).
/// Each round trip also samples the kernel's clock (`docs/time.md`).
async fn run_ping_loop(
    link: Link,
    expected_kernel_id: KernelId,
    close_tx: mpsc::Sender<CloseCause>,
    clock: crate::KernelClockHandle,
) {
    for n in 0..CLOCK_BURST_PINGS {
        if n > 0 {
            tokio::time::sleep(CLOCK_BURST_GAP).await;
        }
        if !ping_once(&link, expected_kernel_id, &close_tx, &clock).await {
            return;
        }
    }

    let mut ticker = tokio::time::interval(PING_INTERVAL);
    // Skip the first immediate tick — the burst above just pinged.
    ticker.tick().await;

    loop {
        ticker.tick().await;
        if !ping_once(&link, expected_kernel_id, &close_tx, &clock).await {
            return;
        }
    }
}

/// One liveness round trip, which is also one clock sample. Returns `false`
/// when the loop should stop — a close cause has already been signalled.
async fn ping_once(
    link: &Link,
    expected_kernel_id: KernelId,
    close_tx: &mpsc::Sender<CloseCause>,
    clock: &crate::KernelClockHandle,
) -> bool {
    // Sampled as close to the wire as this loop can get: the round trip is
    // measured on the monotonic clock, the wallclock pair brackets it.
    let sent = Instant::now();
    let sent_epoch_ns = crate::local_epoch_ns();
    match tokio::time::timeout(PING_TIMEOUT, link.ping()).await {
        Ok(Ok(reply)) => {
            let received = Instant::now();
            let received_epoch_ns = crate::local_epoch_ns();
            if reply.kernel_id != expected_kernel_id {
                log::warn!(
                    "Ping returned kernel_id mismatch: expected {}, got {}",
                    expected_kernel_id, reply.kernel_id
                );
                let _ = close_tx.try_send(CloseCause::KernelIdChanged {
                    expected: expected_kernel_id,
                    got: reply.kernel_id,
                });
                return false;
            }
            observe_clock_sample(
                clock,
                kaijutsu_audio::ClockSample {
                    sent,
                    sent_epoch_ns,
                    kernel_epoch_ns: reply.server_time_ns,
                    received,
                    received_epoch_ns,
                },
            );
            log::trace!("ping ok for kernel_id={}", expected_kernel_id);
            true
        }
        Ok(Err(e)) => {
            log::warn!("ping rpc error: {e}");
            let _ = close_tx.try_send(CloseCause::PingFailed(e.to_string()));
            false
        }
        Err(_) => {
            log::warn!("ping exceeded {:?}", PING_TIMEOUT);
            let _ = close_tx.try_send(CloseCause::PingFailed(format!(
                "timeout {:?}",
                PING_TIMEOUT
            )));
            false
        }
    }
}

/// Fold one round trip into the clock model and publish the result. A sample
/// the model refuses leaves the node stamping with its own clock.
fn observe_clock_sample(clock: &crate::KernelClockHandle, sample: kaijutsu_audio::ClockSample) {
    if !clock.observe(sample) {
        return;
    }
    let snapshot = clock.snapshot();
    if let (Some(offset_ns), Some(uncertainty_ns)) =
        (snapshot.offset_ns, snapshot.uncertainty_ns)
    {
        kaijutsu_telemetry::record_clock_offset(
            offset_ns as f64 / 1_000_000.0,
            uncertainty_ns as f64 / 1_000_000.0,
        );
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────

/// Full jitter applied under the exponential-capped envelope. A bounced
/// kernel is a many-clients event (every app window, every MCP session,
/// every peer dials back at once) — without jitter every one of them lands
/// on the same 1s/2s/4s/.../30s clock ticks and the reconnect wave itself
/// becomes a small thundering herd against the kernel that just came back up.
/// `JITTER_FLOOR` keeps a retry from ever collapsing to ~0s (which would
/// defeat backoff entirely): the realized delay is always at least this
/// fraction of the exponential-capped value, uniformly up to the full value.
const JITTER_FLOOR: f64 = 0.5;

fn backoff_for_attempt(attempt: u32) -> Duration {
    backoff_for_attempt_jittered(attempt, || rand::random_range(0.0..1.0))
}

/// Same exponential-capped schedule as `backoff_for_attempt`, but the jitter
/// unit (expected in `[0.0, 1.0)`) comes from `jitter_source` instead of the
/// OS RNG. Lets tests assert exact bounds (e.g. `0.0` / `1.0` sources) rather
/// than asserting on random output — the RNG itself isn't what we're
/// verifying, the *shape* of the jitter envelope is.
fn backoff_for_attempt_jittered(attempt: u32, jitter_source: impl FnOnce() -> f64) -> Duration {
    let base = (BACKOFF_BASE.as_secs_f64() * 2.0_f64.powi(attempt.saturating_sub(1) as i32))
        .min(BACKOFF_MAX.as_secs_f64());
    let unit = jitter_source().clamp(0.0, 1.0);
    let factor = JITTER_FLOOR + unit * (1.0 - JITTER_FLOOR);
    Duration::from_secs_f64(base * factor)
}

fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ────────────────────────────────────────────────────────────────────────────
// Public spawn function
// ────────────────────────────────────────────────────────────────────────────

/// Run the actor's task and publish `Terminal` if it panics.
///
/// A panicked actor is not respawned. `ActorHandle` holds its own status
/// senders, so the channels stay open after the task dies; without this the
/// last published level (often `Connected`) would stand forever.
async fn supervise_actor<F>(
    run: F,
    status_tx: broadcast::Sender<ConnectionStatus>,
    status_watch_tx: watch::Sender<ConnectionStatus>,
) where
    F: std::future::Future<Output = ()> + 'static,
{
    let Err(join_error) = tokio::task::spawn_local(run).await else {
        return;
    };
    let detail = match join_error.try_into_panic() {
        Ok(payload) => match payload.downcast_ref::<&str>() {
            Some(msg) => (*msg).to_string(),
            None => match payload.downcast_ref::<String>() {
                Some(msg) => msg.clone(),
                None => "non-string panic payload".to_string(),
            },
        },
        Err(join_error) => join_error.to_string(),
    };
    let reason = format!("RPC actor panicked and is not respawned: {detail}");
    log::error!("{reason}");
    let status = ConnectionStatus::Terminal { reason };
    let _ = status_watch_tx.send(status.clone());
    let _ = status_tx.send(status);
}

/// Spawn an RPC actor in the current `LocalSet` context.
///
/// `instance` is a per-actor stable UUID — the server uses
/// `(principal, instance)` to dedupe subscriptions across reconnects, so
/// callers should NOT pass a fresh UUID on every spawn unless they want
/// the server to treat them as a brand-new participant.
///
/// `context_id` is the optional context to (re)join on every Connected
/// transition. If `None`, the actor connects but doesn't bind to a context;
/// later calls to `ActorHandle::join_context` set this and persist for
/// future reconnects.
///
/// `scope_blocks_to_context` makes block-event subscriptions track the joined
/// context instead of being kernel-wide. Single-context clients (e.g. the MCP
/// server) should pass `true` — kernel-wide delivery firehoses their
/// single-threaded RPC executor with foreign-context events. Multi-context
/// clients (the app, which routes every context's events into a per-context
/// cache) must pass `false`.
fn build_actor(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
    subsystem: Subsystem,
) -> (ActorHandle, impl std::future::Future<Output = ()>) {
    let (tx, rx) = mpsc::channel::<ChannelCmd>(CHANNEL_CAPACITY);
    let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
    let (status_tx, _) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
    // Seed the level mirror with Idle — the state the actor starts in, before
    // `run()` issues its first `broadcast_state`.
    let (status_watch_tx, status_watch_rx) = watch::channel(ConnectionStatus::Idle);
    let connection_epoch = Arc::new(AtomicU64::new(0));

    // One slot, shared by the actor (which hands it to every AudioEvents
    // forwarder it builds, reconnects included) and the handle (where a
    // MIDI-capable client installs its worker).
    let midi_exchange = crate::midi_exchange::MidiExchangeSlot::new();

    // Created once, outside the reconnect loop, same as `event_tx`/
    // `status_tx` above: `connect_handshake` rebuilds the kernel-side
    // subscription on every (re)connect, but every receiver this sender
    // ever hands out (via `ActorHandle::ledger`) survives
    // a reconnect untouched.
    let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());

    // One model, shared by the actor's pinger (which feeds it) and the handle
    // (which reads it). Outside the reconnect loop for the same reason as
    // `event_tx`: a reconnect to the same kernel must not lose the offset.
    let clock = crate::KernelClockHandle::new();

    let status_watch_tx_supervisor = status_watch_tx.clone();
    let actor = RpcActor::new(
        config,
        context_id,
        instance,
        scope_blocks_to_context,
        subsystem,
        rx,
        event_tx.clone(),
        status_tx.clone(),
        status_watch_tx,
        connection_epoch.clone(),
        midi_exchange.clone(),
        ledger_tx.clone(),
        clock.clone(),
    );
    let fut = supervise_actor(actor.run(), status_tx.clone(), status_watch_tx_supervisor);
    let handle = ActorHandle {
        tx,
        event_tx,
        status_tx,
        status_watch_rx,
        connection_epoch,
        midi_exchange,
        ledger_tx,
        clock,
    };
    (handle, fut)
}

pub fn spawn_actor(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
) -> ActorHandle {
    let (handle, fut) = build_actor(config, context_id, instance, scope_blocks_to_context, Subsystem::Ui);
    tokio::task::spawn_local(fut);
    handle
}

/// Spawn an audio-rig RPC actor in the current `LocalSet` context.
///
/// It dials `kaijutsu-audio`, the one RPC subsystem a `KeyRole::Audio` key opens.
pub fn spawn_audio_actor(config: SshConfig, instance: String) -> AudioActorHandle {
    let (handle, fut) = build_actor(config, None, instance, false, Subsystem::Audio);
    tokio::task::spawn_local(fut);
    AudioActorHandle(handle)
}

/// Spawn the RPC actor on its own dedicated OS thread with a single-threaded
/// Tokio runtime and `LocalSet`.
///
/// Use this when the caller runs UI rendering or other synchronous work on its
/// main thread (such as `kaijutsu-tui` or `kaijutsu-app`): the Cap'n Proto RPC
/// system, SSH I/O, and liveness pinger never stall behind client drawing. The
/// thread exits cleanly once all [`ActorHandle`] clones are dropped.
pub fn spawn_actor_thread(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
) -> std::io::Result<ActorHandle> {
    spawn_actor_thread_inner(config, context_id, instance, scope_blocks_to_context, Subsystem::Ui)
}

/// Spawn an audio-rig RPC actor on its own dedicated OS thread (`kaijutsu-audio`
/// primary channel; never opens `kaijutsu-ui`).
pub fn spawn_audio_actor_thread(
    config: SshConfig,
    instance: String,
) -> std::io::Result<AudioActorHandle> {
    spawn_actor_thread_inner(config, None, instance, false, Subsystem::Audio).map(AudioActorHandle)
}

fn spawn_actor_thread_inner(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
    subsystem: Subsystem,
) -> std::io::Result<ActorHandle> {
    let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("kaijutsu-actor".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("kaijutsu-actor: failed to build runtime: {e}");
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            rt.block_on(async move {
                let (handle, fut) = build_actor(
                    config,
                    context_id,
                    instance,
                    scope_blocks_to_context,
                    subsystem,
                );
                if handle_tx.send(handle).is_err() {
                    return;
                }
                local.run_until(fut).await;
                // Drop LocalSet inside block_on so russh teardown still has a reactor.
                drop(local);
            });
        })?;
    handle_rx.recv().map_err(|_| {
        std::io::Error::other("kaijutsu-actor thread exited before initializing")
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The calls [`TurnKernel`] saw: the context, and `immediate` when the
    /// call was an interrupt.
    type TurnCalls = std::rc::Rc<std::cell::RefCell<Vec<(ContextId, Option<bool>)>>>;

    /// Answers `turnInFlight` with `active`, and records the two calls an
    /// interrupt can make.
    struct TurnKernel {
        active: bool,
        calls: TurnCalls,
    }

    impl crate::ui_capnp::ui_kernel::Server for TurnKernel {
        async fn turn_in_flight(
            self: capnp::capability::Rc<Self>,
            params: crate::ui_capnp::ui_kernel::TurnInFlightParams,
            mut results: crate::ui_capnp::ui_kernel::TurnInFlightResults,
        ) -> Result<(), capnp::Error> {
            let id = ContextId::try_from_slice(params.get()?.get_context_id()?).unwrap();
            self.calls.borrow_mut().push((id, None));
            results.get().set_in_flight(self.active);
            Ok(())
        }
        async fn interrupt_context(
            self: capnp::capability::Rc<Self>,
            params: crate::ui_capnp::ui_kernel::InterruptContextParams,
            mut results: crate::ui_capnp::ui_kernel::InterruptContextResults,
        ) -> Result<(), capnp::Error> {
            let params = params.get()?;
            let id = ContextId::try_from_slice(params.get_context_id()?).unwrap();
            self.calls.borrow_mut().push((id, Some(params.get_immediate())));
            results.get().set_success(true);
            Ok(())
        }
    }

    #[tokio::test]
    async fn turn_liveness_keyboard_interrupt_checks_the_kernel_before_closing_a_continuation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for active in [false, true] {
                    let calls = TurnCalls::default();
                    let kernel = TurnKernel { active, calls: std::rc::Rc::clone(&calls) };
                    let (mut actor, _far) = connected_actor(capnp_rpc::new_client(kernel)).await;
                    let (handle, mut commands) = ActorHandle::never_answers_for_test();
                    let id = ContextId::new();
                    let task = tokio::spawn(async move { handle.interrupt_if_active(id, true).await });
                    let (close_tx, _close_rx) = mpsc::channel(1);
                    while let Some(ChannelCmd { command, span }) = commands.0.recv().await {
                        actor.dispatch(command, close_tx.clone(), span);
                    }
                    assert_eq!(task.await.unwrap().unwrap(), active);
                    let mut expected = vec![(id, None)];
                    if active {
                        expected.push((id, Some(true)));
                    }
                    assert_eq!(*calls.borrow(), expected, "an idle context is not interrupted");
                }
            })
            .await;
    }

    /// A panic in the actor's task reaches both status channels as
    /// `Terminal`, naming the panic.
    #[tokio::test]
    async fn supervised_actor_panic_publishes_terminal() {
        let (status_tx, mut status_rx) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (watch_tx, watch_rx) = watch::channel(ConnectionStatus::Idle);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(supervise_actor(
                async { panic!("actor fell over") },
                status_tx,
                watch_tx,
            ))
            .await;

        let ConnectionStatus::Terminal { reason } = watch_rx.borrow().clone() else {
            panic!("level is {:?}, expected Terminal", watch_rx.borrow());
        };
        assert!(reason.contains("panicked"), "reason: {reason}");
        assert!(reason.contains("actor fell over"), "reason: {reason}");
        assert!(matches!(
            status_rx.try_recv(),
            Ok(ConnectionStatus::Terminal { .. })
        ));
    }

    /// An actor task that returns normally publishes nothing of its own.
    #[tokio::test]
    async fn supervised_actor_clean_exit_publishes_nothing() {
        let (status_tx, mut status_rx) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (watch_tx, watch_rx) = watch::channel(ConnectionStatus::Idle);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(supervise_actor(async {}, status_tx, watch_tx))
            .await;
        assert!(matches!(*watch_rx.borrow(), ConnectionStatus::Idle));
        assert!(status_rx.try_recv().is_err());
    }

    /// A kernel-wide client's filter stays empty regardless of a joined
    /// context or extra watches — an unscoped client's delivery is already
    /// unconstrained, so nothing can narrow it.
    #[test]
    fn watched_filter_kernel_wide_client_stays_empty() {
        let joined = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(ContextId::new());
        assert_eq!(watched_filter_contexts(false, Some(joined), &extra), Vec::new());
    }

    /// A scoped client with a joined context and no extras watches exactly
    /// the joined context.
    #[test]
    fn watched_filter_scoped_client_with_no_extras_watches_joined_only() {
        let joined = ContextId::new();
        let extra = BTreeSet::new();
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// Adding an extra context watches both the joined context and the
    /// extra, deduplicated and in a stable (sorted) order.
    #[test]
    fn watched_filter_adding_an_extra_watches_joined_plus_extra() {
        let joined = ContextId::new();
        let other = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(other);

        let mut expected = vec![joined, other];
        expected.sort();
        assert_eq!(watched_filter_contexts(true, Some(joined), &extra), expected);
    }

    /// Removing an extra takes it back out of the watched set — modeled here
    /// as the caller's `BTreeSet` no longer containing it (the actor-level
    /// `remove` semantics live in `RpcCommand::WatchContexts`'s handler,
    /// which this pure helper doesn't own).
    #[test]
    fn watched_filter_removing_an_extra_drops_it() {
        let joined = ContextId::new();
        let removed = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(removed);
        assert!(watched_filter_contexts(true, Some(joined), &extra).contains(&removed));

        extra.remove(&removed);
        assert!(!watched_filter_contexts(true, Some(joined), &extra).contains(&removed));
    }

    /// Adding the joined context as an extra does not duplicate it in the
    /// watched set.
    #[test]
    fn watched_filter_extra_matching_joined_does_not_duplicate() {
        let joined = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(joined);
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// The joined context is watched by virtue of being joined, not by
    /// membership in `extra` — so it can never be dropped by removing it
    /// from `extra` (there is nothing to remove; `remove` only ever mutates
    /// the extra set, never `context_id`).
    #[test]
    fn watched_filter_joined_context_is_not_extra_and_cannot_be_removed_via_extra() {
        let joined = ContextId::new();
        let extra = BTreeSet::new(); // "removing" joined from extra is a no-op: it was never there
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// The exponential-capped *shape* of the schedule, isolated from jitter
    /// by pinning the jitter source at its top (`1.0` ⇒ `factor == 1.0`, no
    /// reduction) so this test still pins exact values.
    #[test]
    fn backoff_curve_caps_at_max() {
        assert_eq!(backoff_for_attempt_jittered(1, || 1.0).as_secs(), 1);
        assert_eq!(backoff_for_attempt_jittered(2, || 1.0).as_secs(), 2);
        assert_eq!(backoff_for_attempt_jittered(3, || 1.0).as_secs(), 4);
        assert_eq!(backoff_for_attempt_jittered(4, || 1.0).as_secs(), 8);
        assert_eq!(backoff_for_attempt_jittered(5, || 1.0).as_secs(), 16);
        // 32s capped to 30s
        assert_eq!(backoff_for_attempt_jittered(6, || 1.0).as_secs(), 30);
        assert_eq!(backoff_for_attempt_jittered(20, || 1.0).as_secs(), 30);
    }

    /// Jitter never collapses a retry toward zero: the floor keeps every
    /// realized delay at least `JITTER_FLOOR` of the exponential-capped
    /// value, even when the jitter source returns the minimum unit.
    #[test]
    fn jitter_floor_bounds_the_minimum_delay() {
        let base = backoff_for_attempt_jittered(4, || 1.0); // 8s, no reduction
        let floored = backoff_for_attempt_jittered(4, || 0.0); // minimum jitter unit
        assert_eq!(floored.as_secs_f64(), base.as_secs_f64() * JITTER_FLOOR);
    }

    /// Jitter never exceeds the exponential-capped envelope — the unit source
    /// is clamped even if a (misbehaving) source returns something outside
    /// `[0.0, 1.0)`.
    #[test]
    fn jitter_never_exceeds_the_unjittered_envelope() {
        let base = backoff_for_attempt_jittered(6, || 1.0); // at the 30s cap
        let over = backoff_for_attempt_jittered(6, || 5.0); // out-of-range source
        assert_eq!(over.as_secs_f64(), base.as_secs_f64());
    }

    /// Two different jitter units at the same attempt produce two different
    /// delays — this is the actual thundering-herd fix: without jitter every
    /// client reconnecting to the same bounced kernel lands on the identical
    /// 1s/2s/4s/.../30s tick.
    #[test]
    fn jitter_spreads_same_attempt_across_a_range() {
        let a = backoff_for_attempt_jittered(5, || 0.0);
        let b = backoff_for_attempt_jittered(5, || 1.0);
        assert!(a < b, "jitter should spread delays at a fixed attempt: {a:?} vs {b:?}");
    }

    /// The production entry point (`backoff_for_attempt`, OS-RNG-backed)
    /// always stays within the `[floor, envelope]` bounds regardless of what
    /// the RNG draws — run enough samples that a bug producing an
    /// out-of-bounds factor would show up virtually every run.
    #[test]
    fn backoff_for_attempt_stays_within_jitter_bounds() {
        let envelope = backoff_for_attempt_jittered(4, || 1.0).as_secs_f64();
        let floor = envelope * JITTER_FLOOR;
        for _ in 0..200 {
            let d = backoff_for_attempt(4).as_secs_f64();
            assert!(
                (floor..=envelope).contains(&d),
                "backoff {d} outside [{floor}, {envelope}]"
            );
        }
    }

    /// A verdict must survive the one place every dispatch path funnels
    /// through, and must not be mistaken for a lost connection. Both were
    /// live defects: a `Refusal` flattened here became a retryable-looking
    /// string, and each retry minted another durable ask.
    ///
    /// Falsified by moving either typed arm below the catch-all in
    /// `classify_rpc_error`, or by deleting it.
    #[test]
    fn a_verdict_keeps_its_type_and_never_reads_as_a_disconnect() {
        let (close_tx, mut close_rx) = mpsc::channel(4);

        let refusal = kaijutsu_types::Refusal {
            kind: kaijutsu_types::RefusalKind::Pending,
            reason: "the approval gate is waiting on a human".to_string(),
            subject: "shell_write".to_string(),
            ask: Some(kaijutsu_types::AskRef {
                request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
                status: kaijutsu_types::AskStatus::Pending,
            }),
            remedy: None,
        };
        match classify_rpc_error(crate::RpcError::Refused(refusal), &close_tx) {
            CallError::Refused(r) => {
                assert_eq!(r.ask_id(), Some("01a05d19-0000-7000-8000-000000000000"));
                assert_eq!(r.kind, kaijutsu_types::RefusalKind::Pending);
            }
            other => panic!("a refusal must stay a refusal, got {other:?}"),
        }

        match classify_rpc_error(
            crate::RpcError::Vfs {
                kind: kaijutsu_types::VfsErrorKind::NotFound,
                path: "/v/missing".to_string(),
            },
            &close_tx,
        ) {
            CallError::Vfs { kind, .. } => assert!(kind.is_absent()),
            other => panic!("a VFS verdict must stay typed, got {other:?}"),
        }

        assert!(
            close_rx.try_recv().is_err(),
            "a verdict is not a lost connection and must not tear one down",
        );
    }

    #[test]
    fn is_disconnect_classifier_matches_capnp_kinds() {
        assert!(is_disconnect_error("Disconnected: Peer disconnected"));
        assert!(is_disconnect_error("disconnected from peer"));
        assert!(!is_disconnect_error("Failed: invalid context ID"));
        assert!(!is_disconnect_error("Overloaded: too many requests"));
    }

    /// The deadline the gate-reaching calls run under
    /// must clear the broker's cap for the gate-capable instance, or the
    /// client would give up before the broker even has a chance to cancel —
    /// racing the broker's `Timeout` instead of reporting the gate's own
    /// reason. Enforced here rather than left to the shared
    /// `gate_ladder_fires_caller_first` test in `kaijutsu-types`, because
    /// THIS crate is the one that could silently pass the wrong constant to
    /// `call_within` — a typo'd `RPC_CALL_TIMEOUT`
    /// or `gate::BROKER_CALL` would still compile.
    #[test]
    fn gated_command_deadline_clears_the_broker_call_cap() {
        let deadline = kaijutsu_types::timeout::gate::CLIENT_CALL;
        assert!(
            deadline > kaijutsu_types::timeout::gate::BROKER_CALL,
            "the client's per-call deadline for a gate-capable command must \
             outlast the broker's cap ({:?}), or the client gives up first \
             and destroys the broker's/gate's honest error \
             (client deadline {:?})",
            kaijutsu_types::timeout::gate::BROKER_CALL,
            deadline
        );
        // A genuinely wedged RPC must still report far sooner than the gate
        // deadline would ever be reached — this isn't a blanket raise of
        // every command's timeout, just the two that can reach the gate.
        assert!(
            RPC_CALL_TIMEOUT < deadline,
            "the gated deadline should be strictly longer than the default \
             request-tier RPC_CALL_TIMEOUT, or there was no defect to fix"
        );
    }

    // ── Forwarded calls ──────────────────────────────────────────────────

    /// A kernel that never answers, except where a test needs a verdict.
    struct StubKernel;

    impl crate::ui_capnp::ui_kernel::Server for StubKernel {
        async fn drift_queue(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::DriftQueueParams,
            _: crate::ui_capnp::ui_kernel::DriftQueueResults,
        ) -> Result<(), capnp::Error> {
            std::future::pending().await
        }
        async fn drift_cancel(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::DriftCancelParams,
            _: crate::ui_capnp::ui_kernel::DriftCancelResults,
        ) -> Result<(), capnp::Error> {
            Err(capnp::Error::disconnected("Peer disconnected.".into()))
        }
        async fn execute_kj(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::ExecuteKjParams,
            _: crate::ui_capnp::ui_kernel::ExecuteKjResults,
        ) -> Result<(), capnp::Error> {
            std::future::pending().await
        }
    }

    /// A kernel whose `subscribeTurnEvents` fails with `turns`. The other
    /// mandatory subscriptions succeed.
    struct SubscribeKernel {
        turns: capnp::Error,
    }

    impl crate::ui_capnp::ui_kernel::Server for SubscribeKernel {
        async fn subscribe_blocks_filtered(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::SubscribeBlocksFilteredParams,
            _: crate::ui_capnp::ui_kernel::SubscribeBlocksFilteredResults,
        ) -> Result<(), capnp::Error> {
            Ok(())
        }
        async fn subscribe_editor(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::SubscribeEditorParams,
            _: crate::ui_capnp::ui_kernel::SubscribeEditorResults,
        ) -> Result<(), capnp::Error> {
            Ok(())
        }
        async fn subscribe_turn_events(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::SubscribeTurnEventsParams,
            _: crate::ui_capnp::ui_kernel::SubscribeTurnEventsResults,
        ) -> Result<(), capnp::Error> {
            Err(self.turns.clone())
        }
    }

    /// A kernel whose schema lacks `subscribeTurnEvents`: the generated
    /// default answers for it.
    struct NoTurnsKernel;

    impl crate::ui_capnp::ui_kernel::Server for NoTurnsKernel {
        async fn subscribe_blocks_filtered(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::SubscribeBlocksFilteredParams,
            _: crate::ui_capnp::ui_kernel::SubscribeBlocksFilteredResults,
        ) -> Result<(), capnp::Error> {
            Ok(())
        }
        async fn subscribe_editor(
            self: capnp::capability::Rc<Self>,
            _: crate::ui_capnp::ui_kernel::SubscribeEditorParams,
            _: crate::ui_capnp::ui_kernel::SubscribeEditorResults,
        ) -> Result<(), capnp::Error> {
            Ok(())
        }
    }

    /// Subscribe against `kernel` and feed a failure to an actor that is
    /// `Connecting`, returning the state it settles in.
    async fn settled_after_subscribing(
        kernel: impl crate::ui_capnp::ui_kernel::Server + 'static,
    ) -> ActorState {
        let kernel = KernelHandle::for_test(capnp_rpc::new_client(kernel), None);
        let (event_tx, _) = broadcast::channel(8);
        let (block_client, filter) = block_events_client_and_filter(&event_tx, Vec::new());
        let outcome = subscribe_mandatory(
            &kernel,
            block_client,
            &filter,
            "test-instance",
            capnp_rpc::new_client(EditorEventsForwarder { event_tx: event_tx.clone() }),
            capnp_rpc::new_client(TurnEventsForwarder { event_tx }),
        )
        .await;
        let mut actor = test_actor();
        actor.state = ActorState::Connecting { attempt: 1, started_at: Instant::now() };
        actor.on_connect_outcome(outcome.expect_err("the turn subscription fails"));
        actor.state
    }

    #[tokio::test]
    async fn an_unimplemented_mandatory_subscription_is_terminal() {
        tokio::task::LocalSet::new()
            .run_until(async {
                match settled_after_subscribing(NoTurnsKernel).await {
                    ActorState::Terminal { reason } => {
                        assert!(reason.contains("subscribeTurnEvents"), "{reason}");
                        assert!(reason.contains("same revision"), "{reason}");
                    }
                    other => panic!("expected Terminal, got {other:?}"),
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_failed_mandatory_subscription_is_retried() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for error in [
                    capnp::Error::disconnected("Peer disconnected.".into()),
                    capnp::Error::failed("the kernel is shutting down".into()),
                ] {
                    let state = settled_after_subscribing(SubscribeKernel { turns: error }).await;
                    assert!(matches!(state, ActorState::Cooldown { .. }), "got {state:?}");
                }
            })
            .await;
    }

    struct StubConsole;
    impl crate::console_capnp::console::Server for StubConsole {
        async fn execute_kj(
            self: std::rc::Rc<Self>,
            _: crate::console_capnp::console::ExecuteKjParams,
            _: crate::console_capnp::console::ExecuteKjResults,
        ) -> capnp::Result<()> {
            std::future::pending().await
        }
        async fn declare_context_mcp_servers(
            self: std::rc::Rc<Self>,
            _: crate::console_capnp::console::DeclareContextMcpServersParams,
            _: crate::console_capnp::console::DeclareContextMcpServersResults,
        ) -> capnp::Result<()> {
            std::future::pending().await
        }
        async fn repl_exec(
            self: std::rc::Rc<Self>,
            _: crate::console_capnp::console::ReplExecParams,
            _: crate::console_capnp::console::ReplExecResults,
        ) -> capnp::Result<()> {
            std::future::pending().await
        }
    }

    /// An actor in `Connected` against an in-process kernel. The transport behind
    /// `client` is never read; the kernel capability is in-process.
    async fn connected_actor(
        kernel: crate::ui_capnp::ui_kernel::Client,
    ) -> (RpcActor, tokio::io::DuplexStream) {
        use tokio_util::compat::TokioAsyncReadCompatExt;
        let (near, far) = tokio::io::duplex(64 * 1024);
        let client = RpcClient::from_stream(near.compat()).await.unwrap();
        let kernel = KernelHandle::for_test(kernel, Some(capnp_rpc::new_client(StubConsole)));
        let mut actor = test_actor();
        actor.connection = Some(Link::Ui { client, kernel });
        (actor, far)
    }

    #[tokio::test(start_paused = true)]
    async fn hydrate_waits_for_the_server_subscription_before_fetching_a_snapshot() {
        use crate::context_feed::HydrateError;
        use crate::ui_capnp::ui_kernel;
        use std::{cell::Cell, rc::Rc};

        #[derive(Default)]
        struct BootstrapState {
            acknowledged: Cell<bool>,
            snapshots: Cell<usize>,
            snapshots_before_ack: Cell<usize>,
        }

        struct BootstrapKernel {
            state: Rc<BootstrapState>,
            refuse_subscribe: bool,
        }

        impl ui_kernel::Server for BootstrapKernel {
            async fn subscribe_context(
                self: Rc<Self>, _: ui_kernel::SubscribeContextParams, _: ui_kernel::SubscribeContextResults,
            ) -> capnp::Result<()> {
                // Paused time advances only when the actor and its runnable
                // tasks are idle, so an early snapshot can reach the kernel.
                tokio::time::sleep(Duration::from_millis(1)).await;
                if self.refuse_subscribe {
                    return Err(capnp::Error::failed("test subscription refused".into()));
                }
                self.state.acknowledged.set(true);
                Ok(())
            }

            async fn get_blocks(
                self: Rc<Self>, _: ui_kernel::GetBlocksParams, mut results: ui_kernel::GetBlocksResults,
            ) -> capnp::Result<()> {
                let state = &self.state;
                state.snapshots.set(state.snapshots.get() + 1);
                if !state.acknowledged.get() {
                    state.snapshots_before_ack.set(state.snapshots_before_ack.get() + 1);
                }
                results.get().set_version(7);
                results.get().init_blocks(0);
                Ok(())
            }
        }

        tokio::task::LocalSet::new().run_until(async {
            for refuse_subscribe in [false, true] {
                let state = Rc::new(BootstrapState::default());
                let kernel = BootstrapKernel { state: state.clone(), refuse_subscribe };
                let (mut actor, _far) = connected_actor(capnp_rpc::new_client(kernel)).await;
                let (handle, mut commands) = ActorHandle::never_answers_for_test();
                let (close_tx, _close_rx) = mpsc::channel(1);
                let context = ContextId::new();
                let hydration = handle.hydrate_context(context);
                tokio::pin!(hydration);
                let result = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        tokio::select! {
                            result = &mut hydration => break result,
                            update = actor.internal_rx.recv() => {
                                actor.apply_internal(update.expect("actor owns its internal sender"));
                            }
                            command = commands.0.recv() => {
                                let ChannelCmd { command, span } = command.expect("handle still owns its command channel");
                                actor.dispatch(command, close_tx.clone(), span);
                            }
                        }
                    }
                }).await.expect("hydration answers after the subscription RPC");

                assert_eq!(state.snapshots_before_ack.get(), 0, "getBlocks ran before subscribeContext acknowledged");
                if refuse_subscribe {
                    assert!(matches!(result, Err(HydrateError::Subscribe(_))), "refused subscribe must fail hydration");
                    assert_eq!(state.snapshots.get(), 0, "a refused subscription must not fetch a snapshot");
                } else {
                    let (mirror, _feed) = result.expect("hydration succeeds after subscribe ACK");
                    assert_eq!(mirror.context_id(), context);
                    assert_eq!(mirror.version(), 7);
                    assert_eq!(state.snapshots.get(), 1);
                }
            }
        }).await;
    }

    /// Issue one call through the handle and the actor's connected dispatch,
    /// and return its result with whatever close cause it signalled.
    async fn dispatched<T: Send + 'static>(
        issue: impl AsyncFnOnce(ActorHandle) -> Result<T, CallError> + 'static,
    ) -> (Result<T, CallError>, Option<CloseCause>) {
        let (mut actor, _far) = connected_actor(capnp_rpc::new_client(StubKernel)).await;
        let (handle, mut commands) = ActorHandle::never_answers_for_test();
        let (close_tx, mut close_rx) = mpsc::channel(1);
        let call = tokio::task::spawn_local(async move { issue(handle).await });
        let ChannelCmd { command, span } = commands.0.recv().await.unwrap();
        actor.dispatch(command, close_tx, span);
        let result = call.await.unwrap();
        (result, close_rx.try_recv().ok())
    }

    async fn deadline_of<T: Send + std::fmt::Debug + 'static>(
        issue: impl AsyncFnOnce(ActorHandle) -> Result<T, CallError> + 'static,
    ) -> Duration {
        match dispatched(issue).await.0 {
            Err(CallError::Timeout(deadline)) => deadline,
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_forwarded_call_keeps_its_deadline() {
        use kaijutsu_types::timeout::{gate, tiers};
        tokio::task::LocalSet::new()
            .run_until(async {
                let ctx = ContextId::new();
                assert_eq!(deadline_of(async |h: ActorHandle| h.drift_queue().await).await, RPC_CALL_TIMEOUT);
                assert_eq!(
                    deadline_of(async move |h: ActorHandle| h.execute_kj(ctx, vec![]).await).await,
                    gate::CLIENT_CALL,
                );
                assert_eq!(
                    deadline_of(async move |h: ActorHandle| h.execute_kj_quiet(ctx, vec![]).await).await,
                    gate::CLIENT_CALL,
                );
                assert_eq!(
                    deadline_of(async move |h: ActorHandle| h.declare_context_mcp_servers(ctx, vec![]).await).await,
                    tiers::WORK,
                );
                assert_eq!(
                    deadline_of(async |h: ActorHandle| h.repl_exec(1, String::new()).await).await,
                    Duration::from_secs(600),
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_forwarded_call_on_a_dead_connection_asks_the_actor_to_close() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (result, cause) = dispatched(async |h: ActorHandle| h.drift_cancel(1).await).await;
                assert!(matches!(result, Err(CallError::Rpc(_))), "{result:?}");
                assert!(matches!(cause, Some(CloseCause::RpcError(_))), "{cause:?}");
            })
            .await;
    }

    #[tokio::test]
    async fn a_forwarded_call_fails_at_once_while_not_connected() {
        let (handle, mut commands) = ActorHandle::never_answers_for_test();
        let mut actor = test_actor();
        for state in [
            ActorState::Connecting { attempt: 2, started_at: Instant::now() },
            ActorState::Terminal { reason: "refused".into() },
        ] {
            let terminal = matches!(state, ActorState::Terminal { .. });
            actor.state = state;
            let handle = handle.clone();
            let call = tokio::spawn(async move { handle.drift_queue().await });
            let command = commands.0.recv().await.unwrap().command;
            if terminal {
                actor.reject_terminal(command);
                assert!(matches!(call.await.unwrap(), Err(CallError::PermanentlyFailed(r)) if r == "refused"));
            } else {
                actor.reject_not_ready(command);
                assert!(matches!(
                    call.await.unwrap(),
                    Err(CallError::NotReady(NotReadyReason::Connecting { attempt: 2 }))
                ));
            }
        }
    }

    /// Records each span's name and the names of its ancestors.
    #[derive(Clone, Default)]
    struct SpanScopes(Arc<std::sync::Mutex<Vec<Scope>>>);

    type Scope = (String, Vec<String>);

    impl<S> tracing_subscriber::Layer<S> for SpanScopes
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_new_span(
            &self,
            _: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let span = ctx.span(id).expect("a new span is in the registry");
            let ancestors = span.scope().skip(1).map(|s| s.name().to_string()).collect();
            self.0.lock().unwrap().push((span.name().to_string(), ancestors));
        }
    }

    /// `list_peers` has no other caller in this test binary, so its callsites
    /// are first seen under this test's subscriber.
    #[tokio::test]
    async fn a_forwarded_call_runs_inside_the_callers_span() {
        use tracing_subscriber::layer::SubscriberExt;
        let scopes = SpanScopes::default();
        let subscriber = tracing_subscriber::registry().with(scopes.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        tokio::task::LocalSet::new()
            .run_until(async {
                let _ = dispatched(async |h: ActorHandle| {
                    h.list_peers().instrument(tracing::info_span!("caller")).await
                })
                .await;
            })
            .await;
        let seen = scopes.0.lock().unwrap();
        let (_, ancestors) = seen
            .iter()
            .find(|(name, _)| name == "rpc_client.list_peers")
            .unwrap_or_else(|| panic!("no kernel call span in {seen:?}"));
        assert_eq!(ancestors, &["list_peers", "caller"]);
    }

    #[test]
    fn close_cause_terminal_distinguishes() {
        assert!(CloseCause::Shutdown.is_terminal());
        assert!(!CloseCause::RpcError("disc".into()).is_terminal());
        assert!(!CloseCause::PingFailed("timeout".into()).is_terminal());
        assert!(!CloseCause::KernelIdChanged {
            expected: KernelId::new(),
            got: KernelId::new(),
        }
        .is_terminal());
    }

    #[test]
    fn call_error_displays_helpfully() {
        let e = CallError::NotReady(NotReadyReason::Connecting { attempt: 3 });
        let s = e.to_string();
        assert!(s.contains("connecting"), "got: {s}");
        assert!(s.contains("3"), "got: {s}");
    }

    /// A ping's clock sample must reach the model the handle reads, and
    /// nothing else: before any ping the handle stamps with the local clock,
    /// after one it stamps in the kernel's domain. The harbor↔ember skew is
    /// the case that matters — 100.9 s is far larger than every staleness
    /// bound in `kaijutsu-audio::timebase`, so a node that fails to learn it
    /// silently degrades every fold.
    #[test]
    fn a_ping_sample_lands_in_the_clock_the_handle_reads() {
        let (handle, _cmds) = ActorHandle::never_answers_for_test();
        let local = crate::local_epoch_ns();
        assert_eq!(handle.clock_handle().snapshot().samples, 0, "unsampled at construction");
        assert!(
            handle.kernel_now_ns().abs_diff(local) < Duration::from_secs(1).as_nanos() as u64,
            "identity before any ping"
        );

        let skew_ns = 100_900_000_000u64;
        let sent = Instant::now();
        observe_clock_sample(
            &handle.clock_handle(),
            kaijutsu_audio::ClockSample {
                sent,
                sent_epoch_ns: local,
                kernel_epoch_ns: local + skew_ns + 1_000_000,
                received: sent + Duration::from_millis(2),
                received_epoch_ns: local + 2_000_000,
            },
        );

        let snapshot = handle.clock_handle().snapshot();
        assert_eq!(snapshot.samples, 1, "the sample landed");
        let offset = snapshot.offset_ns.expect("an offset was learned");
        assert!(
            offset.abs_diff(skew_ns as i64) <= 1_000_000,
            "learned the skew within half a round trip, got {offset}"
        );
        assert!(
            handle.kernel_now_ns() > local + skew_ns - Duration::from_secs(1).as_nanos() as u64,
            "the handle now stamps in the kernel's domain"
        );
    }

    /// A reply without a wallclock leaves the model unsampled rather than
    /// teaching it an offset of minus fifty-six years.
    #[test]
    fn a_stampless_reply_teaches_the_clock_nothing() {
        let (handle, _cmds) = ActorHandle::never_answers_for_test();
        let local = crate::local_epoch_ns();
        let sent = Instant::now();
        let reply = crate::rpc::PingReply {
            kernel_id: KernelId::new(),
            server_time_ns: 0,
        };
        observe_clock_sample(
            &handle.clock_handle(),
            kaijutsu_audio::ClockSample {
                sent,
                sent_epoch_ns: local,
                kernel_epoch_ns: reply.server_time_ns,
                received: sent + Duration::from_millis(2),
                received_epoch_ns: local + 2_000_000,
            },
        );
        assert_eq!(handle.clock_handle().snapshot().samples, 0, "no sample from a stampless reply");
        assert!(
            handle.kernel_now_ns().abs_diff(crate::local_epoch_ns())
                < Duration::from_secs(1).as_nanos() as u64,
            "the node keeps stamping with its own clock"
        );
    }

    /// Build a bare `RpcActor` for state-machine unit tests. No network I/O:
    /// `RpcActor::new` only wires in-memory channels, so the state transition
    /// methods (`start_closing`/`finish_closing`/...) are exercisable without
    /// a live connection.
    fn test_actor() -> RpcActor {
        let (_tx, rx) = mpsc::channel(8);
        let (event_tx, _) = broadcast::channel(8);
        let (status_tx, _) = broadcast::channel(8);
        let (status_watch_tx, _) = watch::channel(ConnectionStatus::Idle);
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());
        RpcActor::new(
            SshConfig::default(),
            None,
            "test-actor".to_string(),
            false,
            Subsystem::Ui,
            rx,
            event_tx,
            status_tx,
            status_watch_tx,
            connection_epoch,
            crate::midi_exchange::MidiExchangeSlot::new(),
            ledger_tx,
            crate::KernelClockHandle::new(),
        )
    }

    #[test]
    fn connected_transition_advances_connection_epoch() {
        let actor = test_actor();
        assert_eq!(actor.connection_epoch.load(Ordering::Acquire), 0);
        assert_eq!(actor.advance_connection_epoch(), 1);
        assert_eq!(actor.advance_connection_epoch(), 2);
    }

    /// A released context feed must actually leave `context_feeds`, or
    /// `resubscribe_context_feeds` walks it into the next reconnect and
    /// re-issues a subscribe whose receiver nobody holds. The removal must
    /// also be surgical: unsubscribing one context must not
    /// touch another's live feed.
    #[test]
    fn unsubscribing_a_context_removes_its_feed_before_the_next_reconnect_replay() {
        let mut actor = test_actor();
        let released = ContextId::new();
        let kept = ContextId::new();
        let (released_tx, _released_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (kept_tx, _kept_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        actor.context_feeds.insert(released, released_tx);
        actor.context_feeds.insert(kept, kept_tx);

        actor.unsubscribe_context_feed(released);

        assert!(
            !actor.context_feeds.contains_key(&released),
            "unsubscribe must remove the entry, or the next reconnect's \
             resubscribe_context_feeds would replay it and re-issue a dead \
             subscribe"
        );
        assert!(
            actor.context_feeds.contains_key(&kept),
            "unsubscribe must be surgical: another context's feed must survive"
        );

        // Trigger the reconnect replay itself. `test_actor()` has no live
        // connection, so `issue_context_feed` no-ops for any entry it would
        // still find — but the removed context is no longer even a
        // candidate: the loop only ever visits what's left in the map.
        actor.resubscribe_context_feeds();
        assert!(!actor.context_feeds.contains_key(&released));
    }

    /// A feed whose receiver was dropped (an evicted context, or a dropped
    /// `unsubscribe_context` command) must not be re-issued on a reconnect.
    #[test]
    fn resubscribe_prunes_feeds_whose_receiver_is_gone() {
        let mut actor = test_actor();
        let gone = ContextId::new();
        let held = ContextId::new();
        let (gone_tx, gone_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (held_tx, _held_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        actor.context_feeds.insert(gone, gone_tx);
        actor.context_feeds.insert(held, held_tx);
        drop(gone_rx);

        actor.resubscribe_context_feeds();

        assert!(
            !actor.context_feeds.contains_key(&gone),
            "a feed nobody reads must leave the reconnect table"
        );
        assert!(actor.context_feeds.contains_key(&held), "a live feed stays");
    }

    /// Subscribing or unsubscribing a context feed while the actor is
    /// `Connecting` or in `Cooldown` must record/remove the intent and reply
    /// `Ok(())` rather than failing with `NotReady` — `enter_connected` will
    /// replay the recorded feeds once the connection lands.
    #[test]
    fn subscribe_and_unsubscribe_context_succeed_while_connecting() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 1,
            started_at: Instant::now(),
        };
        let ctx = ContextId::new();
        let (feed_tx, _feed_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (sub_reply_tx, mut sub_reply_rx) = tokio::sync::oneshot::channel();
        actor.reject_not_ready(RpcCommand::SubscribeContext {
            context_id: ctx,
            sender: feed_tx,
            reply: sub_reply_tx,
        });

        assert!(
            matches!(sub_reply_rx.try_recv(), Ok(Ok(()))),
            "SubscribeContext while Connecting must succeed as recorded intent"
        );
        assert!(
            actor.context_feeds.contains_key(&ctx),
            "SubscribeContext while Connecting must be stored in context_feeds"
        );

        let (unsub_reply_tx, mut unsub_reply_rx) = tokio::sync::oneshot::channel();
        actor.reject_not_ready(RpcCommand::UnsubscribeContext {
            context_id: ctx,
            reply: unsub_reply_tx,
        });
        assert!(
            matches!(unsub_reply_rx.try_recv(), Ok(Ok(()))),
            "UnsubscribeContext while Connecting must succeed"
        );
        assert!(
            !actor.context_feeds.contains_key(&ctx),
            "UnsubscribeContext while Connecting must remove the recorded intent"
        );
    }

    #[tokio::test]
    async fn failed_context_resubscribe_emits_terminated_instead_of_freezing() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (_obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        pump_context_feed(
            ctx,
            sender,
            true,
            Ok(Err(crate::RpcError::ServerError("transient failure".into()))),
            obs_rx,
        )
        .await;

        assert!(
            matches!(
                consumer_rx.try_recv(),
                Ok(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
            ),
            "failed subscribe must emit Terminated (not Resubscribed, not silent exit)"
        );
    }

    #[tokio::test]
    async fn timed_out_context_resubscribe_emits_terminated_instead_of_freezing() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (_obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        let elapsed = tokio::time::timeout(
            Duration::from_nanos(0),
            std::future::pending::<Result<(), crate::RpcError>>(),
        )
        .await;
        pump_context_feed(ctx, sender, true, elapsed, obs_rx).await;

        assert!(
            matches!(
                consumer_rx.try_recv(),
                Ok(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
            ),
            "timed out subscribe must emit Terminated so the consumer recovers"
        );
    }

    #[tokio::test]
    async fn successful_context_resubscribe_announces_resubscribed_before_deltas() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        // Pre-queue a delivery before pumping to prove Resubscribed still lands first.
        obs_tx
            .send(crate::context_feed::FeedEvent::Changed(
                crate::context_feed::ContextDelivery {
                    context_id: ctx,
                    events: Vec::new(),
                    version: 42,
                },
            ))
            .await
            .unwrap();
        drop(obs_tx);

        pump_context_feed(ctx, sender, true, Ok(Ok(())), obs_rx).await;

        assert!(matches!(
            consumer_rx.try_recv(),
            Ok(crate::context_feed::FeedEvent::Resubscribed)
        ));
        assert!(matches!(
            consumer_rx.try_recv(),
            Ok(crate::context_feed::FeedEvent::Changed(d)) if d.version == 42
        ));
    }

    /// `finish_closing` must carry `Closing::attempt` through to `Cooldown::next_attempt`.
    #[test]
    fn finish_closing_carries_attempt_count_from_connecting_through_cooldown() {
        let mut actor = test_actor();
        // Simulate the 3rd handshake attempt in flight when the pipe dies.
        actor.state = ActorState::Connecting {
            attempt: 3,
            started_at: Instant::now(),
        };
        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        assert!(
            matches!(actor.state, ActorState::Closing { attempt: 3, .. }),
            "start_closing should capture the in-flight attempt: {:?}",
            actor.state
        );

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => {
                assert_eq!(
                    next_attempt, 4,
                    "backoff should climb to attempt 4, not reset to 1"
                );
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// Same carry-through, but leaving from `Cooldown` (a reconnect attempt
    /// itself failed before ever reaching `Connecting` — e.g. the dial threw
    /// immediately). `next_attempt` on the Cooldown we're leaving must carry
    /// forward, not reset.
    #[test]
    fn finish_closing_carries_attempt_count_from_cooldown_through_cooldown() {
        let mut actor = test_actor();
        actor.state = ActorState::Cooldown {
            next_attempt: 5,
            until: Instant::now(),
            last_error: "prior failure".into(),
        };
        actor.start_closing(CloseCause::PingFailed("timeout".into()));
        assert!(
            matches!(actor.state, ActorState::Closing { attempt: 5, .. }),
            "start_closing should carry the pending Cooldown attempt: {:?}",
            actor.state
        );

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => {
                assert_eq!(next_attempt, 6);
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// Closing from a healthy `Connected` carries attempt 0 — the next
    /// reconnect is attempt 1, not a continuation of some prior backoff.
    #[test]
    fn finish_closing_starts_fresh_backoff_after_a_healthy_connection_drops() {
        let mut actor = test_actor();
        actor.state = ActorState::Connected {
            since: Instant::now(),
        };
        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        assert!(matches!(actor.state, ActorState::Closing { attempt: 0, .. }));

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => assert_eq!(next_attempt, 1),
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// A terminal cause (`Shutdown`) skips backoff entirely and settles
    /// `Terminal`, regardless of the carried attempt count.
    #[test]
    fn finish_closing_terminal_cause_ignores_attempt_count() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 7,
            started_at: Instant::now(),
        };
        actor.start_closing(CloseCause::Shutdown);
        actor.finish_closing();
        assert!(matches!(actor.state, ActorState::Terminal { .. }));
    }

    /// Transient connect failures stay in `Cooldown`, without settling `Terminal`.
    #[test]
    fn reconnect_never_gives_up_while_the_kernel_stays_down() {
        let mut actor = test_actor();
        for i in 1..=200u32 {
            actor.state = ActorState::Connecting {
                attempt: i,
                started_at: Instant::now(),
            };
            actor.on_connect_outcome(ConnectOutcome::Transient("connection refused".into()));
            match &actor.state {
                ActorState::Cooldown { next_attempt, .. } => {
                    assert_eq!(
                        *next_attempt,
                        i + 1,
                        "attempt count should climb by exactly one per cycle"
                    );
                }
                other => panic!(
                    "reconnect gave up after {i} attempts against a still-down kernel: {other:?}"
                ),
            }
        }
    }

    /// Persistent reconnect state (`peer_registration`, `context_id`)
    /// survives a close -> cooldown cycle so `connect_handshake` can replay it.
    #[test]
    fn reconnect_state_survives_a_full_close_cooldown_cycle() {
        let mut actor = test_actor();
        let (peer_tx, _peer_rx) = mpsc::channel(1);
        actor.peer_registration = Some(Registration::AudioNode(
            PeerConfig {
                nick: "ann".into(),
                instance: "inst-1".into(),
            },
            peer_tx,
        ));
        actor.context_id = Some(ContextId::new());
        actor.state = ActorState::Connected {
            since: Instant::now(),
        };

        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        actor.finish_closing();

        assert!(
            matches!(actor.state, ActorState::Cooldown { .. }),
            "expected Cooldown, got {:?}",
            actor.state
        );
        assert!(
            actor.peer_registration.is_some(),
            "peer registration must survive close→cooldown so connect_handshake re-attaches"
        );
        assert_eq!(actor.peer_registration.as_ref().unwrap().config().nick, "ann");
        assert!(
            actor.context_id.is_some(),
            "context_id must survive close→cooldown so connect_handshake re-joins it"
        );
    }

    #[test]
    fn attach_peer_during_connecting_keeps_intent_and_replays_once() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 2,
            started_at: Instant::now(),
        };
        // The current handshake already took its snapshot, so this declaration
        // must be replayed on the Connected edge instead of waiting for yet
        // another reconnect.
        assert!(actor.peer_registration_for_handshake().is_none());

        let (peer_tx, mut peer_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_not_ready(RpcCommand::Attach {
            registration: Registration::AudioNode(PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            }, peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::NotReady(NotReadyReason::Connecting { attempt: 2 })))
        ));
        let Some(Registration::AudioNode(config, replay_tx)) = actor.take_pending_peer_registration() else {
            panic!("a connect-time audio node declaration replays on Connected with its request channel");
        };
        assert_eq!(config.nick, "acp/toad");
        assert!(
            actor.take_pending_peer_registration().is_none(),
            "one declaration must not produce duplicate registrations"
        );

        let (invocation_reply, _invocation_result) = oneshot::channel();
        replay_tx
            .try_send(AudioNodeInvocation {
                action: "ping".into(),
                params: vec![],
                reply: invocation_reply,
            })
            .ok().expect("replay must retain the original invocation receiver");
        assert_eq!(peer_rx.try_recv().unwrap().action, "ping");
    }

    #[test]
    fn attach_peer_during_cooldown_is_owned_by_next_handshake() {
        let mut actor = test_actor();
        actor.state = ActorState::Cooldown {
            next_attempt: 4,
            until: Instant::now(),
            last_error: "kernel restarting".into(),
        };
        let (peer_tx, _peer_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_not_ready(RpcCommand::Attach {
            registration: Registration::AudioNode(PeerConfig {
                nick: "mcp".into(),
                instance: "mcp-1".into(),
            }, peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::NotReady(NotReadyReason::Cooldown {
                ref last_error,
                ..
            }))) if last_error == "kernel restarting"
        ));
        let registration = actor
            .peer_registration_for_handshake()
            .expect("next handshake should own cooldown declaration");
        assert_eq!(registration.config().nick, "mcp");
        assert!(actor.take_pending_peer_registration().is_none());
    }

    /// Only the kernel's own answer ends a daemon. A connection that dies
    /// during the attach can report the same `Failed` kind.
    #[test]
    fn only_the_kernels_answer_is_an_attach_refusal() {
        use crate::RpcError;
        let remote = |kind| capnp::Error::new(kind, "remote exception: attachAudioNode: no".into());
        for refusal in [
            RpcError::Capnp(remote(capnp::ErrorKind::Failed)),
            RpcError::Capnp(remote(capnp::ErrorKind::Unimplemented)),
            RpcError::SubsystemRefused { subsystem: "kaijutsu-audio".into() },
        ] {
            assert!(is_attach_refusal(&refusal), "{refusal}");
        }
        for loss in [
            RpcError::Capnp(remote(capnp::ErrorKind::Disconnected)),
            RpcError::Capnp(remote(capnp::ErrorKind::Overloaded)),
            RpcError::Capnp(capnp::Error::disconnected("Peer disconnected.".into())),
            RpcError::Capnp(capnp::Error::failed("connection reset by peer".into())),
            RpcError::NotConnected,
            RpcError::CapabilityLost,
        ] {
            assert!(!is_attach_refusal(&loss), "{loss}");
        }
    }

    /// Only an audio node holds back `Connected`, and only until a handshake
    /// or the attach that follows it takes the declaration.
    #[test]
    fn an_ordinary_peer_declaration_does_not_hold_back_connected() {
        let mut actor = test_actor();
        let config = PeerConfig { nick: "audio/example".into(), instance: "one".into() };
        actor.peer_registration = Some(Registration::Peer(config.clone()));
        actor.peer_attach_pending = true;
        assert!(!actor.audio_attach_is_pending());

        actor.peer_registration = Some(Registration::AudioNode(config, mpsc::channel(1).0));
        assert!(actor.audio_attach_is_pending());
        assert!(actor.peer_registration_for_handshake().is_some());
        assert!(!actor.audio_attach_is_pending(), "one declaration attaches once");
    }

    #[test]
    fn terminal_rejection_does_not_remember_peer_intent() {
        let mut actor = test_actor();
        actor.state = ActorState::Terminal {
            reason: "authentication rejected".into(),
        };
        let (peer_tx, _peer_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_terminal(RpcCommand::Attach {
            registration: Registration::AudioNode(PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            }, peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::PermanentlyFailed(_)))
        ));
        assert!(actor.peer_registration.is_none());
        assert!(!actor.peer_attach_pending);
    }

    /// A bind refused for another protocol major settles in `Terminal` rather than retrying.
    #[test]
    fn a_protocol_major_mismatch_reaches_terminal_not_a_retry_loop() {
        let refusal = kaijutsu_types::check_protocol_major(kaijutsu_types::PROTOCOL_MAJOR + 1).unwrap_err();
        let msg = format!("bind: {refusal}");

        // 1. Must classify as non-disconnect, or connect_handshake would
        //    treat it as Transient and retry forever.
        assert!(
            !is_disconnect_error(&msg),
            "a protocol mismatch must not be misclassified as a disconnect: {msg}"
        );

        // 2. Feeding it through the real outcome handler must land in
        //    Terminal, not Cooldown.
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 1,
            started_at: Instant::now(),
        };
        actor.on_connect_outcome(ConnectOutcome::Permanent(msg.clone()));
        match &actor.state {
            ActorState::Terminal { reason } => assert_eq!(reason, &msg),
            other => panic!(
                "protocol mismatch must reach Terminal (no retry), got {other:?}"
            ),
        }

        // 3. A caller's command against that Terminal actor gets
        //    PermanentlyFailed with that reason — not NotReady/Cooldown,
        //    which a caller might reasonably wait out.
        let (peer_tx, _peer_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_terminal(RpcCommand::Attach {
            registration: Registration::AudioNode(PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            }, peer_tx),
            reply: reply_tx,
        });
        match reply_rx.blocking_recv() {
            Ok(Err(CallError::PermanentlyFailed(reason))) => {
                assert!(reason.contains(&refusal), "should carry the kernel's refusal: {reason}");
            }
            other => panic!("expected PermanentlyFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn suspend_parks_actor_and_rejects_rpc_with_suspended_reason() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut actor = test_actor();
                actor.state = ActorState::Cooldown {
                    next_attempt: 3,
                    until: Instant::now() + Duration::from_secs(30),
                    last_error: "network down".into(),
                };

                let (reply_tx, reply_rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::Suspend { reply: reply_tx })
                    .is_none());
                reply_rx.await.unwrap().expect("suspend succeeds");
                assert!(matches!(actor.state, ActorState::Suspended));

                let (info_tx, info_rx) = oneshot::channel();
                actor.reject_not_ready(RpcCommand::Whoami { reply: info_tx });
                assert!(matches!(
                    info_rx.await.unwrap(),
                    Err(CallError::NotReady(NotReadyReason::Suspended))
                ));

                // Resume leaves Suspended and dials from attempt 1.
                let (resume_tx, resume_rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::Resume { reply: resume_tx })
                    .is_none());
                resume_rx.await.unwrap().expect("resume succeeds");
                assert!(matches!(actor.state, ActorState::Connecting { attempt: 1, .. }));
                actor.abort_background_tasks();
            })
            .await;
    }

    #[tokio::test]
    async fn reconnect_now_resets_cooldown_and_dials_attempt_one() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut actor = test_actor();
                actor.state = ActorState::Cooldown {
                    next_attempt: 5,
                    until: Instant::now() + Duration::from_secs(30),
                    last_error: "wifi switched".into(),
                };

                let (tx, rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::ReconnectNow { reply: tx })
                    .is_none());
                rx.await.unwrap().expect("reconnect_now succeeds");
                assert!(matches!(actor.state, ActorState::Connecting { attempt: 1, .. }));
                actor.abort_background_tasks();
            })
            .await;
    }
}
