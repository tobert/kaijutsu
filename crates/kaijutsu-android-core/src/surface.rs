//! `kaijutsu-surface` Cap'n Proto client for Android (`surface.capnp`).
//!
//! Runs a dedicated single-threaded `LocalSet` OS thread that opens the
//! `kaijutsu-surface` SSH subsystem, attaches a `SurfaceClient` capability,
//! pushes `SurfaceState` updates from Kotlin, and queues incoming
//! `SurfaceCommand` requests for Kotlin to execute against local safety gates.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_client::{SshClient, SshConfig};
use kaijutsu_types::{
    PROTOCOL_MAJOR, SSH_SURFACE_SUBSYSTEM, SurfaceCommand, SurfaceCommandOutcome,
    SurfaceCommandReply, SurfaceHello, SurfaceKind, SurfaceState,
};
use kaijutsu_wire::{
    parse_surface_command, set_surface_command_reply, set_surface_hello, set_surface_state,
    surface_capnp::{surface_client, surface_host, surface_session},
    surface_reader_options,
};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::compat::TokioAsyncReadCompatExt;

const RECONNECT_MIN: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
const LOCAL_COMMAND_TIMEOUT: Duration = Duration::from_secs(6);

/// An incoming `SurfaceCommand` waiting for Kotlin to execute and reply to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingSurfaceCommand {
    pub cue_id: String,
    pub command: SurfaceCommand,
}

enum OutboundMsg {
    State(SurfaceState),
    Aliases(Vec<String>),
}

struct PendingQueue {
    incoming: VecDeque<IncomingSurfaceCommand>,
    waiters: HashMap<String, oneshot::Sender<SurfaceCommandReply>>,
    closed: bool,
}

pub struct MobileSurfaceController {
    state: Mutex<SurfaceState>,
    aliases: Mutex<Vec<String>>,
    pending: Mutex<PendingQueue>,
    incoming_cv: Condvar,
    outbound: Mutex<Option<mpsc::UnboundedSender<OutboundMsg>>>,
    suspended: AtomicBool,
    shutdown: AtomicBool,
    wake: Notify,
}

impl MobileSurfaceController {
    pub fn new(initial_state: SurfaceState) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(initial_state),
            aliases: Mutex::new(Vec::new()),
            pending: Mutex::new(PendingQueue {
                incoming: VecDeque::new(),
                waiters: HashMap::new(),
                closed: false,
            }),
            incoming_cv: Condvar::new(),
            outbound: Mutex::new(None),
            suspended: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    pub fn current_state(&self) -> SurfaceState {
        self.state.lock().clone()
    }

    pub fn current_aliases(&self) -> Vec<String> {
        self.aliases.lock().clone()
    }

    /// Update the cached state snapshot and push it over `SurfaceSession.updateState` if attached.
    pub fn update_state(&self, state: SurfaceState) {
        {
            let mut guard = self.state.lock();
            if *guard == state {
                return;
            }
            *guard = state.clone();
        }
        if let Some(tx) = self.outbound.lock().as_ref() {
            let _ = tx.send(OutboundMsg::State(state));
        }
    }

    /// Update local temporary aliases and push over `SurfaceSession.setAliases` if attached.
    pub fn set_aliases(&self, aliases: Vec<String>) {
        *self.aliases.lock() = aliases.clone();
        if let Some(tx) = self.outbound.lock().as_ref() {
            let _ = tx.send(OutboundMsg::Aliases(aliases));
        }
    }

    /// Block up to `timeout_ms` waiting for the next incoming `SurfaceCommand`.
    pub fn poll_command(&self, timeout_ms: u64) -> Option<IncomingSurfaceCommand> {
        let mut q = self.pending.lock();
        if let Some(item) = q.incoming.pop_front() {
            return Some(item);
        }
        if q.closed || timeout_ms == 0 {
            return None;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        while q.incoming.is_empty() && !q.closed {
            let res = self.incoming_cv.wait_until(&mut q, deadline);
            if res.timed_out() {
                break;
            }
        }
        q.incoming.pop_front()
    }

    /// Complete a pending `applyCommand` RPC from Kotlin.
    pub fn reply_command(&self, cue_id: &str, reply: SurfaceCommandReply) -> bool {
        if let Some(ref st) = reply.state {
            *self.state.lock() = st.clone();
        }
        let tx = self.pending.lock().waiters.remove(cue_id);
        if let Some(tx) = tx {
            tx.send(reply).is_ok()
        } else {
            false
        }
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    pub fn wake_reconnect(&self) {
        self.wake.notify_waiters();
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
        let mut q = self.pending.lock();
        q.closed = true;
        q.waiters.clear();
        self.incoming_cv.notify_all();
    }

    fn enqueue_incoming(
        &self,
        cue_id: String,
        command: SurfaceCommand,
    ) -> oneshot::Receiver<SurfaceCommandReply> {
        let (tx, rx) = oneshot::channel();
        let mut q = self.pending.lock();
        if !q.closed {
            q.waiters.insert(cue_id.clone(), tx);
            q.incoming
                .push_back(IncomingSurfaceCommand { cue_id, command });
            self.incoming_cv.notify_one();
        }
        rx
    }
}

struct LocalSurfaceClient {
    controller: Arc<MobileSurfaceController>,
}

impl surface_client::Server for LocalSurfaceClient {
    async fn inspect(
        self: Rc<Self>,
        _params: surface_client::InspectParams,
        mut results: surface_client::InspectResults,
    ) -> capnp::Result<()> {
        let state = self.controller.current_state();
        set_surface_state(results.get().init_state(), &state);
        Ok(())
    }

    async fn apply_command(
        self: Rc<Self>,
        params: surface_client::ApplyCommandParams,
        mut results: surface_client::ApplyCommandResults,
    ) -> capnp::Result<()> {
        let req = params.get()?;
        let cue_id = req.get_cue_id()?.to_str()?.to_string();
        let command = parse_surface_command(req.get_command()?).map_err(capnp::Error::from)?;

        let rx = self.controller.enqueue_incoming(cue_id.clone(), command);
        let reply = match tokio::time::timeout(LOCAL_COMMAND_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) | Err(_) => {
                self.controller.pending.lock().waiters.remove(&cue_id);
                SurfaceCommandReply {
                    outcome: SurfaceCommandOutcome::OutcomeUnknown,
                    state: Some(self.controller.current_state()),
                }
            }
        };
        set_surface_command_reply(results.get().init_outcome(), &reply);
        Ok(())
    }
}

/// Spawn the dedicated `kaijutsu-surface` Cap'n Proto client OS thread.
pub fn spawn_surface_thread(
    ssh_config: SshConfig,
    instance: String,
    label: String,
    controller: Arc<MobileSurfaceController>,
) -> Result<std::thread::JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("kj-surface-client".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("kaijutsu-surface runtime build failed: {e}");
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                run_surface_loop(ssh_config, instance, label, controller).await;
            });
        })
        .map_err(|e| format!("failed to spawn surface thread: {e}"))
}

async fn run_surface_loop(
    ssh_config: SshConfig,
    instance: String,
    label: String,
    controller: Arc<MobileSurfaceController>,
) {
    let mut backoff = RECONNECT_MIN;
    while !controller.shutdown.load(Ordering::SeqCst) {
        if controller.suspended.load(Ordering::SeqCst) {
            controller.wake.notified().await;
            continue;
        }

        let connected =
            run_one_surface_session(&ssh_config, &instance, &label, &controller).await;
        *controller.outbound.lock() = None;

        if controller.shutdown.load(Ordering::SeqCst) {
            break;
        }
        if connected {
            backoff = RECONNECT_MIN;
        } else {
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }

        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = controller.wake.notified() => {
                backoff = RECONNECT_MIN;
            }
        }
    }
}

async fn run_one_surface_session(
    ssh_config: &SshConfig,
    instance: &str,
    label: &str,
    controller: &Arc<MobileSurfaceController>,
) -> bool {
    let mut ssh = SshClient::new(ssh_config.clone());
    let channel = match ssh.connect_subsystem(SSH_SURFACE_SUBSYSTEM).await {
        Ok(ch) => ch,
        Err(e) => {
            tracing::debug!("kaijutsu-surface connect failed: {e}");
            return false;
        }
    };

    let (reader, writer) = channel.into_stream().compat().split();
    let network = twoparty::VatNetwork::new(reader, writer, Side::Client, surface_reader_options());
    let mut rpc = RpcSystem::new(Box::new(network), None);
    let host: surface_host::Client = rpc.bootstrap(Side::Server);
    let disconnect = rpc.get_disconnector();
    let mut rpc_task = tokio::task::spawn_local(rpc);

    let local_client: surface_client::Client = capnp_rpc::new_client(LocalSurfaceClient {
        controller: controller.clone(),
    });

    let hello = SurfaceHello {
        instance: instance.to_string(),
        kind: SurfaceKind::Stand,
        label: label.to_string(),
        initial_aliases: controller.current_aliases(),
        initial_state: controller.current_state(),
    };

    let mut attach = host.attach_surface_request();
    {
        let mut p = attach.get();
        p.set_protocol_major(PROTOCOL_MAJOR);
        p.set_surface(local_client);
        set_surface_hello(p.init_hello(), &hello);
    }

    let session: surface_session::Client = match tokio::time::timeout(
        Duration::from_secs(6),
        attach.send().promise,
    )
    .await
    {
        Ok(Ok(resp)) => match resp.get().and_then(|r| r.get_session()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("kaijutsu-surface attach response invalid: {e}");
                let _ = disconnect.await;
                rpc_task.abort();
                return false;
            }
        },
        Ok(Err(e)) => {
            tracing::debug!("kaijutsu-surface attach refused: {e}");
            let _ = disconnect.await;
            rpc_task.abort();
            return false;
        }
        Err(_) => {
            tracing::debug!("kaijutsu-surface attach timed out");
            let _ = disconnect.await;
            rpc_task.abort();
            return false;
        }
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundMsg>();
    *controller.outbound.lock() = Some(out_tx);

    // Pump state/alias updates until disconnect, suspend, or shutdown.
    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.tick().await;

    loop {
        if controller.shutdown.load(Ordering::SeqCst) || controller.suspended.load(Ordering::SeqCst)
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), disconnect).await;
            rpc_task.abort();
            return true;
        }
        tokio::select! {
            _ = &mut rpc_task => return true,
            _ = controller.wake.notified() => {
                if controller.shutdown.load(Ordering::SeqCst) || controller.suspended.load(Ordering::SeqCst) {
                    let _ = tokio::time::timeout(Duration::from_secs(1), disconnect).await;
                    rpc_task.abort();
                    return true;
                }
            }
            _ = ping_interval.tick() => {
                let ping = session.ping_request();
                if tokio::time::timeout(Duration::from_secs(5), ping.send().promise).await.is_err() {
                    let _ = tokio::time::timeout(Duration::from_secs(1), disconnect).await;
                    rpc_task.abort();
                    return true;
                }
            }
            maybe = out_rx.recv() => match maybe {
                Some(OutboundMsg::State(mut state)) => {
                    // Coalesce bursty UI state updates to the newest snapshot.
                    while let Ok(next) = out_rx.try_recv() {
                        match next {
                            OutboundMsg::State(newer) => state = newer,
                            OutboundMsg::Aliases(aliases) => {
                                let _ = send_aliases(&session, &aliases).await;
                            }
                        }
                    }
                    let mut req = session.update_state_request();
                    set_surface_state(req.get().init_state(), &state);
                    if tokio::time::timeout(Duration::from_secs(4), req.send().promise).await.is_err() {
                        let _ = tokio::time::timeout(Duration::from_secs(1), disconnect).await;
                        rpc_task.abort();
                        return true;
                    }
                }
                Some(OutboundMsg::Aliases(aliases)) => {
                    if send_aliases(&session, &aliases).await.is_err() {
                        let _ = tokio::time::timeout(Duration::from_secs(1), disconnect).await;
                        rpc_task.abort();
                        return true;
                    }
                }
                None => return true,
            }
        }
    }
}

async fn send_aliases(session: &surface_session::Client, aliases: &[String]) -> Result<(), ()> {
    let mut req = session.set_aliases_request();
    {
        let mut list = req.get().init_aliases(aliases.len() as u32);
        for (idx, alias) in aliases.iter().enumerate() {
            list.set(idx as u32, alias);
        }
    }
    tokio::time::timeout(Duration::from_secs(4), req.send().promise)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    Ok(())
}
