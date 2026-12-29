//! `builtin.perform` — play one ABC note on one consented endpoint.
//!
//! Compiled for tests only: nothing issues consent or registers this server
//! in a running kernel, and no audio node implements its two actions.
//!
//! The model supplies notation and nothing else. The voice, channel,
//! velocity, attachment and endpoint generation come from a one-shot
//! [`Consent`]. A binding makes the tool visible; it is not consent.
//!
//! The sink owns the Note Off. `perform_note` is answered at Note On, because
//! the server forwards a node one request at a time and a cancel must not
//! wait behind the note it ends. The broker drops this server's future on
//! cancellation, so the early end is sent by a drop guard.
//!
//! Leases order the consents of one `PerformServer`. Nothing persists them:
//! after a kernel restart or a wall-clock step back, new leases can be lower
//! than ones a surviving sink has used. That sink refuses them and plays
//! nothing until the leases pass its last one.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use kaijutsu_abc::performance::{JdXiSession, plan_single_note};
use kaijutsu_audio::performance::{
    AckOutcome, EndReason, EndReceipt, EndRequest, LeaseId, NoteAck, NoteLease, NoteRequest,
};
use kaijutsu_types::ContextState;
use parking_lot::Mutex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::OwnedPermit;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

use crate::Kernel;
use crate::audio_nodes::{AUDIO_ACTIONS, AudioNodeInfo, AudioRequest};
use crate::invocation::Invocation;
use crate::kernel_db::KernelDb;
use crate::performance::Consent;

use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlayNoteParams {
    /// One ABC tune holding exactly one note, in the voice you were given.
    pub abc: String,
}

/// How long to wait for the answer to `perform_end`. The note is off by then;
/// only the receipt is outstanding.
const RECEIPT_WAIT: Duration = Duration::from_secs(2);

type Reply = oneshot::Receiver<Result<Vec<u8>, String>>;

fn audio_request(action: &str, params: &impl Serialize) -> (AudioRequest, Reply) {
    assert!(AUDIO_ACTIONS.contains(&action), "'{action}' is not an audio node action");
    let params = serde_json::to_vec(params).expect("a request of integers and strings serializes");
    let (reply, receiver) = oneshot::channel();
    (AudioRequest { action: action.into(), params, reply }, receiver)
}

/// A note the sink may be sounding. Dropping it asks the sink to end the note,
/// on a queue slot reserved before the note was sent.
struct Sounding {
    end: Option<OwnedPermit<AudioRequest>>,
    lease: NoteLease,
}

impl Sounding {
    /// Ask for the end, once. `None` if already asked or the node is gone: a
    /// request queued after its receiver is dropped is never answered.
    fn send_end(&mut self) -> Option<Reply> {
        let permit = self.end.take()?;
        let (request, reply) = audio_request("perform_end", &EndRequest { lease: self.lease.id.0, scope: self.lease.scope.0 });
        let sender = permit.send(request);
        (!sender.is_closed()).then_some(reply)
    }
}

impl Drop for Sounding {
    fn drop(&mut self) {
        self.send_end();
    }
}

fn refused(reason: impl std::fmt::Display) -> McpError {
    McpError::Protocol(format!("play_note: {reason}"))
}

/// Points where a test changes the world mid-call. Each runs once.
#[derive(Default)]
struct Seams {
    /// The notation is planned; nothing has been checked for the send.
    planned: Seam,
    /// Every check has passed; the next step queues the note.
    checked: Seam,
}

type Seam = Mutex<Option<Box<dyn FnOnce() + Send>>>;

fn reach(seam: &Seam) {
    let step = seam.lock().take();
    if let Some(step) = step {
        step();
    }
}

pub struct PerformServer {
    instance_id: InstanceId,
    kernel: Weak<Kernel>,
    consent: Mutex<Option<Consent>>,
    last_lease: Mutex<u64>,
    seams: Seams,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl PerformServer {
    pub const INSTANCE: &'static str = "builtin.perform";
    pub const TOOL: &'static str = "play_note";

    pub fn new(kernel: &Arc<Kernel>) -> Self {
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            kernel: Arc::downgrade(kernel),
            consent: Mutex::new(None),
            last_lease: Mutex::new(0),
            seams: Seams::default(),
            notif_tx: broadcast::channel(16).0,
        }
    }

    /// Replace the held consent with one built on a fresh lease. The lease
    /// lock is held until the consent is in place, so of two racing issuers
    /// the one with the newer lease is the one left installed.
    fn issue(&self, build: impl FnOnce(LeaseId) -> Option<Consent>) -> bool {
        let mut last = self.last_lease.lock();
        *last = epoch_now_ns().max(*last + 1);
        let consent = build(LeaseId(*last));
        let issued = consent.is_some();
        *self.consent.lock() = consent;
        issued
    }

    /// Plan the notation, then check authority, spend the consent and queue
    /// the note. An error means nothing was sent.
    ///
    /// The checks and the send share one critical section with no await. A
    /// binding write, archive or retirement needs the database lock and an
    /// attach or detach needs the registry lock, so each lands before the
    /// checks or after the note is queued. Locks are taken in the order
    /// consent, database, registry.
    fn start(&self, kernel: &Kernel, inv: &Invocation, abc: &str) -> McpResult<(Sounding, Reply)> {
        let no_consent = || refused("no matching session consent");
        let (planned_for, session) = {
            let held = self.consent.lock();
            let consent = held.as_ref().filter(|consent| consent.held_by(inv)).ok_or_else(no_consent)?;
            let session = JdXiSession::new(&[(consent.voice.as_str(), consent.channel)], consent.velocity).map_err(refused)?;
            (consent.lease, session)
        };
        let planned = plan_single_note(abc, &session).map_err(refused)?;
        reach(&self.seams.planned);

        let mut held = self.consent.lock();
        let consent = held.as_mut().filter(|consent| consent.held_by(inv)).ok_or_else(no_consent)?;
        if consent.lease != planned_for {
            return Err(refused("the consent changed while the notation was planned; nothing was sent"));
        }
        let db = kernel.kernel_db().lock();
        let nodes = kernel.audio_nodes().read();
        self.authorize(&db, inv, &consent.provider)?;

        // Both slots before the consent is spent: a note is never queued
        // without room for its end.
        let reserve = || consent.sender.clone().try_reserve_owned().map_err(|e| match e {
            TrySendError::Full(_) => refused("the audio node is busy; nothing was sent"),
            TrySendError::Closed(_) => refused("the audio node disconnected; nothing was sent"),
        });
        let (note_slot, end_slot) = (reserve()?, reserve()?);

        // The wire carries whole milliseconds; round up, never to zero.
        let hold_ms = planned.hold.as_micros().div_ceil(1000) as u64;
        // Read before `now`, so the wall-clock expiry is not later than the lease's.
        let epoch = epoch_now_ns();
        let now = Instant::now();
        let lease = consent.take(
            inv, &nodes, planned.note.channel, planned.note.pitch, planned.note.velocity,
            Duration::from_millis(hold_ms), now,
        ).map_err(refused)?;
        let (request, ack) = audio_request("perform_note", &NoteRequest {
            lease: lease.id.0,
            scope: lease.scope.0,
            device: lease.endpoint.device.clone(),
            address: lease.endpoint.address.clone(),
            generation: lease.endpoint.generation,
            channel: lease.channel,
            note: lease.note,
            velocity: lease.velocity,
            hold_ms,
            expires_epoch_ns: epoch.saturating_add((lease.expires_at - now).as_nanos() as u64),
        });
        let sounding = Sounding { end: Some(end_slot), lease };
        reach(&self.seams.checked);
        note_slot.send(request);
        Ok((sounding, ack))
    }

    /// Whether `inv` may play on `provider` now, read from the database
    /// rather than the broker's cache: the broker checked the binding before
    /// the PreCall hooks, which can wait on a person.
    fn authorize(&self, db: &KernelDb, inv: &Invocation, provider: &AudioNodeInfo) -> McpResult<()> {
        let context = inv.context_id.ok_or_else(|| refused("the call has no context"))?;
        let row = db.get_context(context).map_err(refused)?
            .filter(|row| row.context_state == ContextState::Live && row.archived_at.is_none() && row.concluded_at.is_none())
            .ok_or_else(|| refused("the context is not live"))?;
        if row.performer != Some(inv.actor_id) {
            return Err(refused("the caller is not the context's performer"));
        }
        let live = |principal| db.get_character(principal).map_err(refused)
            .map(|row| row.filter(|row| row.retired_at.is_none()));
        if live(inv.actor_id)?.is_none() {
            return Err(refused("the caller is not a live character"));
        }
        let node = &provider.node;
        if live(provider.principal)?.is_none_or(|row| row.name != *node) {
            return Err(refused(format!("the audio node is not held by the live character '{node}'")));
        }
        let read = db.binding_read(context)
            .map_err(|e| McpError::BindingUnavailable { context, reason: e.to_string() })?;
        if !read.binding.is_some_and(|binding| binding.allows_tool(&self.instance_id, Self::TOOL)) {
            return Err(McpError::CapabilityDenied { instance: self.instance_id.clone(), tool: Self::TOOL.into() });
        }
        Ok(())
    }
}

fn epoch_now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is past 1970").as_nanos() as u64
}

#[async_trait]
impl McpServerLike for PerformServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: Self::TOOL.to_string(),
            description: Some(
                "Play one ABC note on the instrument a person opened for this session. Each opening plays one note.".to_string(),
            ),
            input_schema: tool_input_schema::<PlayNoteParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let PlayNoteParams { abc } = serde_json::from_value(params.arguments)?;
        let kernel = self.kernel.upgrade().ok_or_else(|| refused("the kernel is shutting down"))?;
        // From here every early return, and the broker dropping this future,
        // drops `sounding` and so asks the sink to end the note.
        let (mut sounding, ack) = self.start(&kernel, &ctx.inv, &abc)?;
        // Only the sink's own answer about this note settles whether it
        // sounded. An error can come from the path after the Note On.
        let unanswered = |why: &str| refused(format!(
            "no valid answer from the audio node ({why}); whether the note sounded is unknown, and the consent is spent"
        ));
        let bytes = tokio::time::timeout_at(sounding.lease.expires_at.into(), ack).await
            .map_err(|_| unanswered("timed out"))?
            .map_err(|_| unanswered("it dropped the request"))?
            .map_err(|reason| unanswered(&reason))?;
        let ack: NoteAck = serde_json::from_slice(&bytes).map_err(|e| unanswered(&e.to_string()))?;
        if (ack.lease, ack.scope) != (sounding.lease.id.0, sounding.lease.scope.0) {
            return Err(unanswered("it answered for another note"));
        }
        if let AckOutcome::Refused { reason } = ack.outcome {
            return Err(refused(format!("the audio node refused the note and nothing sounded: {reason}")));
        }
        tokio::time::sleep(sounding.lease.hold).await;

        let unknown = |why: &str| refused(format!("the note started, but how it ended is unknown: {why}"));
        let reply = sounding.send_end().ok_or_else(|| unknown("the audio node disconnected"))?;
        let bytes = tokio::time::timeout(RECEIPT_WAIT, reply).await
            .map_err(|_| unknown("the audio node did not answer"))?
            .map_err(|_| unknown("the audio node dropped the request"))?
            .map_err(|reason| unknown(&reason))?;
        let receipt: EndReceipt = serde_json::from_slice(&bytes).map_err(|e| unknown(&e.to_string()))?;
        let lease = &sounding.lease;
        if (receipt.lease, receipt.scope) != (lease.id.0, lease.scope.0) {
            return Err(unknown("the receipt is for another note"));
        }
        // A late start leaves less of the lease than the hold asked for, and
        // the receipt does not say how long the note sounded.
        let ended = match receipt.reason {
            EndReason::Deadline => "The sink ended it at its deadline, which comes before the full hold if the note started late.",
            EndReason::Requested => "It was ended by request.",
            EndReason::NeverStarted => return Err(unknown("the audio node says it never started")),
        };
        let requested_hold_ms = lease.hold.as_millis() as u64;
        let mut result = KernelToolResult::text(format!(
            "Played MIDI note {} on channel {}, requested hold {requested_hold_ms} ms. {ended}",
            lease.note, lease.channel + 1,
        ));
        result.structured = Some(serde_json::json!({
            "lease": receipt.lease,
            "scope": receipt.scope,
            "reason": receipt.reason,
            "requested_hold_ms": requested_hold_ms,
        }));
        Ok(result)
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use futures::future::BoxFuture;
    use kaijutsu_audio::performance::{
        ClockReading, EndpointRoute, MAX_LEASE_LIFETIME, NoteSink, ScopeId,
    };
    use kaijutsu_types::{PrincipalId, SessionId};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::kj::KjDispatcher;
    use crate::kj::test_helpers::{register_context_with_model, test_dispatcher};
    use crate::mcp::{
        Capability, ContextToolBinding, Hook, HookAction, HookBody, HookEntry, HookId, InstancePolicy,
    };

    const NODE: &str = "audio/test";
    /// 100 ms.
    const SHORT: &str = "X:1\nT:one\nV:lead\nM:4/4\nL:1/4\nQ:1/4=600\nK:C\nC|\n";
    /// 1.5 s: long enough that an early Note Off cannot be the deadline.
    const LONG: &str = "X:1\nT:one\nV:lead\nM:4/4\nL:1/4\nQ:1/4=40\nK:C\nC|\n";
    const EARLY: Duration = Duration::from_millis(1000);
    const WAIT: Duration = Duration::from_secs(5);
    const ON: [u8; 3] = [0x99, 60, 80];
    const OFF: [u8; 3] = [0x89, 60, 0];

    #[derive(Clone, Debug, PartialEq)]
    enum Event {
        Request(String),
        Sent { generation: u64, bytes: [u8; 3] },
    }

    fn sent(generation: u64, bytes: [u8; 3]) -> Event {
        Event::Sent { generation, bytes }
    }

    fn request(action: &str) -> Event {
        Event::Request(action.into())
    }

    /// How the mock answers `perform_note` once the note is on.
    #[derive(Clone, Copy, PartialEq)]
    enum Ack {
        Reply,
        /// Drop the reply channel.
        Lose,
        /// Keep the reply channel open and never answer.
        Withhold,
        /// Answer, then lose the connection. The sink's timer keeps running.
        ReplyThenDisconnect,
        /// The note is on, but the path back reports an error.
        ForwardFails,
        /// Acknowledge some other lease.
        WrongLease,
        /// Acknowledge some other scope.
        WrongScope,
        /// Reply with an empty object.
        Empty,
        /// Take this long to read the request, then reply.
        After(Duration),
    }

    type Log = Arc<Mutex<Vec<(Instant, Event)>>>;
    type Routes = Arc<Mutex<Vec<EndpointRoute>>>;

    /// A sink with no device: it records what a real one would send.
    async fn mock_sink(mut rx: mpsc::Receiver<AudioRequest>, routes: Routes, ack: Ack, synced: bool, log: Log) {
        let mut sink = NoteSink::new(ScopeId(1));
        let mut withheld: Vec<oneshot::Sender<Result<Vec<u8>, String>>> = Vec::new();
        let mut open = true;
        let record = |event| log.lock().push((Instant::now(), event));
        loop {
            let deadline = sink.next_deadline();
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()), if deadline.is_some() => {
                    if let Some(off) = sink.advance(Instant::now()) {
                        record(sent(off.target.generation, off.message.bytes()));
                    }
                }
                received = rx.recv(), if open => {
                    let Some(AudioRequest { action, params, reply }) = received else {
                        open = false;
                        continue;
                    };
                    record(request(&action));
                    match action.as_str() {
                        "perform_note" => {
                            let note: NoteRequest = serde_json::from_slice(&params).unwrap();
                            let answer = |lease, scope, outcome| Ok(serde_json::to_vec(&NoteAck { lease, scope, outcome }).unwrap());
                            if let Ack::After(delay) = ack {
                                tokio::time::sleep(delay).await;
                            }
                            let clock = synced.then(|| ClockReading { kernel_epoch_ns: epoch_now_ns(), uncertainty_ns: 1_000_000 });
                            let started = sink.start(&note, &routes.lock(), clock, Instant::now());
                            let on = match started {
                                Ok(on) => on,
                                Err(e) => {
                                    let _ = reply.send(answer(note.lease, note.scope, AckOutcome::Refused { reason: e.to_string() }));
                                    continue;
                                }
                            };
                            record(sent(on.target.generation, on.message.bytes()));
                            match ack {
                                Ack::Lose => drop(reply),
                                Ack::Withhold => withheld.push(reply),
                                Ack::ForwardFails => {
                                    let _ = reply.send(Err("the forward timed out".into()));
                                }
                                Ack::Empty => {
                                    let _ = reply.send(Ok(b"{}".to_vec()));
                                }
                                Ack::WrongLease => {
                                    let _ = reply.send(answer(note.lease + 1, note.scope, AckOutcome::Started));
                                }
                                Ack::WrongScope => {
                                    let _ = reply.send(answer(note.lease, note.scope + 1, AckOutcome::Started));
                                }
                                Ack::Reply | Ack::ReplyThenDisconnect | Ack::After(_) => {
                                    let _ = reply.send(answer(note.lease, note.scope, AckOutcome::Started));
                                }
                            }
                            if ack == Ack::ReplyThenDisconnect {
                                rx.close();
                                open = false;
                            }
                        }
                        "perform_end" => {
                            let end: EndRequest = serde_json::from_slice(&params).unwrap();
                            let answer = match sink.end(end, Instant::now()) {
                                Ok((receipt, off)) => {
                                    if let Some(off) = off {
                                        record(sent(off.target.generation, off.message.bytes()));
                                    }
                                    Ok(serde_json::to_vec(&receipt).unwrap())
                                }
                                Err(e) => Err(e.to_string()),
                            };
                            let _ = reply.send(answer);
                        }
                        other => panic!("the tool sent '{other}'"),
                    }
                }
                else => break,
            }
        }
    }

    struct World {
        d: Arc<KjDispatcher>,
        ctx: CallContext,
        server: Arc<PerformServer>,
        node: AudioNodeInfo,
        sender: mpsc::Sender<AudioRequest>,
        /// Taken by [`World::start_sink`].
        rx: Option<mpsc::Receiver<AudioRequest>>,
        routes: Routes,
        log: Log,
    }

    async fn world(capacity: usize) -> World {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let actor = PrincipalId::new();
        let context = register_context_with_model(&d, Some("perform"), None, actor, &[]);
        let ctx = CallContext::new(actor, context, SessionId::new(), d.kernel().id());
        let server = Arc::new(PerformServer::new(d.kernel()));
        let broker = d.kernel().broker();
        broker.set_kj_dispatcher(&d).await;
        // Without a database the broker keeps bindings only in its cache.
        broker.set_db(d.kernel_db().clone()).await;
        broker.register_silently(server.clone(), InstancePolicy::default()).await.unwrap();
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Instance(InstanceId::new(PerformServer::INSTANCE)));
        broker.set_binding(context, binding).await.unwrap();
        let (sender, rx) = mpsc::channel(capacity);
        let node = attach(d.kernel(), NODE, "one", sender.clone());
        World {
            d, ctx, server, node, sender,
            rx: Some(rx),
            routes: Arc::new(Mutex::new(routes(7))),
            log: Log::default(),
        }
    }

    async fn playing(ack: Ack) -> World {
        let mut w = world(8).await;
        w.start_sink(ack, true);
        assert!(w.consent(7, Instant::now()));
        w
    }

    fn routes(generation: u64) -> Vec<EndpointRoute> {
        vec![EndpointRoute { device: "jd-xi".into(), address: "test:1".into(), generation }]
    }

    /// The live character `name`, created on first use.
    fn character(kernel: &Kernel, name: &str) -> PrincipalId {
        let db = kernel.kernel_db().lock();
        match db.get_character_by_name(name).unwrap() {
            Some(row) => row.principal_id,
            None => {
                let principal_id = PrincipalId::new();
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: None, console_ctx: None, mcp_hub_ctx: None, principal_id, name: name.into(),
                    created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
                principal_id
            }
        }
    }

    /// Attach `node`, creating its character on first use.
    fn attach(kernel: &Kernel, node: &str, instance: &str, sender: mpsc::Sender<AudioRequest>) -> AudioNodeInfo {
        let principal = character(kernel, node);
        kernel.audio_nodes().write().attach(node, instance, principal, sender).unwrap()
    }

    impl World {
        fn start_sink(&mut self, ack: Ack, synced: bool) {
            let rx = self.rx.take().expect("one sink");
            tokio::spawn(mock_sink(rx, self.routes.clone(), ack, synced, self.log.clone()));
        }

        fn consent(&self, generation: u64, issued: Instant) -> bool {
            self.server.issue(|lease| {
                let endpoint = routes(generation)[0].pin();
                Consent::new(lease, &self.ctx.inv, &self.node, self.sender.clone(), endpoint, "lead", 10, 80, ScopeId(1), issued)
            })
        }

        async fn call(&self, arguments: serde_json::Value, ctx: &CallContext, cancel: CancellationToken) -> McpResult<KernelToolResult> {
            let params = KernelCallParams {
                instance: InstanceId::new(PerformServer::INSTANCE),
                tool: PerformServer::TOOL.into(),
                arguments,
            };
            tokio::time::timeout(WAIT, self.d.kernel().broker().call_tool(params, ctx, cancel)).await.expect("the call returns")
        }

        async fn play(&self, abc: &str) -> McpResult<KernelToolResult> {
            self.call(json!({ "abc": abc }), &self.ctx, CancellationToken::new()).await
        }

        fn events(&self) -> Vec<Event> {
            self.log.lock().iter().map(|(_, event)| event.clone()).collect()
        }

        /// Only what reached the instrument.
        fn midi(&self) -> Vec<Event> {
            self.events().into_iter().filter(|e| matches!(e, Event::Sent { .. })).collect()
        }

        async fn until(&self, what: &str, ready: impl Fn(&Self) -> bool) {
            let started = Instant::now();
            while !ready(self) {
                assert!(started.elapsed() < WAIT, "{what}; saw {:?}", self.events());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        /// One Note On, then one Note Off well before the note's own deadline,
        /// and nothing more once that deadline has passed.
        async fn assert_ended_early(&self) {
            self.until("the note ends", |w| w.midi().len() == 2).await;
            assert_eq!(self.midi(), [sent(7, ON), sent(7, OFF)]);
            let at: Vec<Instant> = self.log.lock().iter()
                .filter(|(_, e)| matches!(e, Event::Sent { .. })).map(|(at, _)| *at).collect();
            assert!(at[1] - at[0] < EARLY, "ended by the request, not the deadline: {:?}", at[1] - at[0]);
            tokio::time::sleep(Duration::from_millis(1700)).await;
            assert_eq!(self.midi().len(), 2, "one Note Off");
        }

        /// The call was refused for `reason` and nothing reached the instrument.
        fn assert_refused(&self, result: McpResult<KernelToolResult>, reason: &str) {
            let error = result.expect_err("the call is refused").to_string();
            assert!(error.contains(reason), "expected '{reason}': {error}");
            assert!(self.midi().is_empty(), "nothing sounded: {:?}", self.midi());
        }

        /// Run `change` once, after planning and before the note is queued.
        fn once_planned(&self, change: impl FnOnce() + Send + 'static) {
            *self.server.seams.planned.lock() = Some(Box::new(change));
        }

        /// Run `change` between the binding check and the tool, as a slow
        /// approval hook would let it happen.
        async fn before_tool(&self, change: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static) {
            self.d.kernel().broker().hooks().write().await.pre_call.entries.push(HookEntry {
                id: HookId("during".into()),
                match_instance: None, match_tool: None, match_context: None, match_principal: None,
                action: HookAction::Invoke(HookBody::Builtin { name: "test.during".into(), hook: Arc::new(During(Box::new(change))) }),
                priority: 0,
                kaish_script_id: None,
            });
        }
    }

    struct During(Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>);

    #[async_trait]
    impl Hook for During {
        async fn invoke(&self, _: &KernelCallParams, _: &CallContext, _: &CancellationToken) -> McpResult<()> {
            (self.0)().await;
            Ok(())
        }
    }

    fn reason(result: &KernelToolResult) -> &str {
        result.structured.as_ref().expect("a structured receipt")["reason"].as_str().expect("a reason")
    }

    // ── one note ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn one_abc_note_through_the_broker_sounds_only_on_the_pinned_sink_and_the_sink_ends_it() {
        let w = playing(Ack::Reply).await;
        let (other_tx, mut other_rx) = mpsc::channel(8);
        attach(w.d.kernel(), "audio/other", "two", other_tx);
        let mut cues = w.d.kernel().block_flows().subscribe("block.render_cue");

        let result = w.play(SHORT).await.unwrap();

        // The Note Off comes before the kernel asks about the note again.
        assert_eq!(w.events(), [request("perform_note"), sent(7, ON), sent(7, OFF), request("perform_end")]);
        assert_eq!(reason(&result), "deadline");
        assert!(other_rx.try_recv().is_err(), "another node is sent nothing");
        assert!(cues.try_recv().is_none(), "no render cue is published");
    }

    #[tokio::test]
    async fn the_sink_ends_the_note_after_losing_the_kernel() {
        let w = playing(Ack::ReplyThenDisconnect).await;
        let error = w.play(SHORT).await.expect_err("no receipt came back").to_string();
        assert!(error.contains("unknown"), "the outcome is not claimed: {error}");
        w.until("the sink ends the note alone", |w| w.midi().len() == 2).await;
        assert_eq!(w.events(), [request("perform_note"), sent(7, ON), sent(7, OFF)]);
    }

    #[tokio::test]
    async fn each_consent_plays_one_note_on_its_own_lease() {
        let w = playing(Ack::Reply).await;
        w.play(SHORT).await.unwrap();
        let error = w.play(SHORT).await.expect_err("consent is spent").to_string();
        assert!(error.contains("no matching session consent"), "{error}");
        assert_eq!(w.midi().len(), 2);
        assert!(w.consent(7, Instant::now()));
        w.play(SHORT).await.unwrap();
        assert_eq!(w.midi(), [sent(7, ON), sent(7, OFF), sent(7, ON), sent(7, OFF)]);
    }

    // ── cancellation and lost replies ───────────────────────────────────────

    /// Start `LONG`, wait for `ready`, then cancel the broker call.
    async fn cancel_when(w: &World, what: &str, ready: impl Fn(&World) -> bool) {
        let cancel = CancellationToken::new();
        let (result, ()) = tokio::join!(w.call(json!({ "abc": LONG }), &w.ctx, cancel.clone()), async {
            w.until(what, ready).await;
            cancel.cancel();
        });
        assert!(matches!(result, Err(McpError::Cancelled)), "{result:?}");
    }

    #[tokio::test]
    async fn cancelling_a_sounding_note_ends_it_once() {
        let w = playing(Ack::Reply).await;
        cancel_when(&w, "the note sounds", |w| !w.midi().is_empty()).await;
        w.assert_ended_early().await;
    }

    #[tokio::test]
    async fn cancelling_before_the_acknowledgement_ends_the_note() {
        let w = playing(Ack::Withhold).await;
        cancel_when(&w, "the note sounds", |w| !w.midi().is_empty()).await;
        w.assert_ended_early().await;
    }

    /// The note is queued and the sink has not read it when the call ends.
    #[tokio::test]
    async fn cancelling_a_queued_note_queues_its_end_behind_it() {
        let mut w = world(8).await;
        assert!(w.consent(7, Instant::now()));
        cancel_when(&w, "the note is queued", |w| w.sender.capacity() < 8).await;
        w.start_sink(Ack::Reply, true);
        w.assert_ended_early().await;
        assert_eq!(w.events(), [request("perform_note"), sent(7, ON), request("perform_end"), sent(7, OFF)]);
    }

    #[tokio::test]
    async fn a_lost_acknowledgement_ends_the_note_and_keeps_consent_spent() {
        let w = playing(Ack::Lose).await;
        let error = w.play(LONG).await.expect_err("the outcome is unknown").to_string();
        assert!(error.contains("unknown"), "{error}");
        w.assert_ended_early().await;
        let error = w.play(SHORT).await.expect_err("no retry").to_string();
        assert!(error.contains("no matching session consent"), "{error}");
    }

    /// The end is reserved before the note is sent, so a queue with room for
    /// only one of them gets neither.
    #[tokio::test]
    async fn a_queue_without_room_for_the_end_is_sent_nothing() {
        let mut w = world(2).await;
        assert!(w.consent(7, Instant::now()));
        let filler = AudioRequest { action: "inventory".into(), params: vec![], reply: oneshot::channel().0 };
        w.sender.try_send(filler).unwrap();
        let result = w.play(SHORT).await;
        w.assert_refused(result, "busy");
        let rx = w.rx.as_mut().unwrap();
        assert_eq!(rx.try_recv().unwrap().action, "inventory");
        assert!(rx.try_recv().is_err(), "nothing else was queued");

        w.start_sink(Ack::Reply, true);
        w.play(SHORT).await.expect("nothing was sent, so consent is unspent");
        assert_eq!(w.midi(), [sent(7, ON), sent(7, OFF)]);
    }

    // ── the sink refuses ────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_sink_without_the_kernel_clock_plays_nothing() {
        let mut w = world(8).await;
        w.start_sink(Ack::Reply, false);
        assert!(w.consent(7, Instant::now()));
        let result = w.play(SHORT).await;
        w.assert_refused(result, "clock");
    }

    #[tokio::test]
    async fn a_replugged_endpoint_plays_only_for_consent_to_its_new_generation() {
        let w = playing(Ack::Reply).await;
        *w.routes.lock() = routes(8);
        let result = w.play(SHORT).await;
        w.assert_refused(result, "replugged");
        assert!(w.consent(8, Instant::now()));
        w.play(SHORT).await.unwrap();
        assert_eq!(w.midi(), [sent(8, ON), sent(8, OFF)]);
    }

    // ── what changed while hooks ran ────────────────────────────────────────

    #[tokio::test]
    async fn consent_that_expires_during_a_hook_plays_nothing() {
        let mut w = world(8).await;
        w.start_sink(Ack::Reply, true);
        // 300 ms of consent left, and the hook takes 400 ms.
        assert!(w.consent(7, Instant::now() - (MAX_LEASE_LIFETIME - Duration::from_millis(300))));
        w.before_tool(|| Box::pin(tokio::time::sleep(Duration::from_millis(400)))).await;
        let result = w.play(SHORT).await;
        w.assert_refused(result, "outside consent");
        assert!(w.consent(7, Instant::now()));
        w.play(SHORT).await.expect("fresh consent outlasts the hook");
    }

    #[tokio::test]
    async fn a_binding_revoked_during_a_hook_plays_nothing() {
        let w = playing(Ack::Reply).await;
        let (broker, context) = (w.d.kernel().broker().clone(), w.ctx.inv.context_id.unwrap());
        w.before_tool(move || {
            let broker = broker.clone();
            Box::pin(async move { broker.set_binding(context, ContextToolBinding::new()).await.unwrap() })
        }).await;
        let result = w.play(SHORT).await;
        w.assert_refused(result, "capability allow-set");
    }

    #[tokio::test]
    async fn an_actor_retired_during_a_hook_plays_nothing() {
        let w = playing(Ack::Reply).await;
        let (kernel, actor) = (w.d.kernel().clone(), w.ctx.inv.actor_id);
        w.before_tool(move || {
            assert!(kernel.kernel_db().lock().retire_character(actor, 1).unwrap());
            Box::pin(async {})
        }).await;
        let result = w.play(SHORT).await;
        w.assert_refused(result, "not a live character");
    }

    /// The replacement has the same node, instance and principal, and a sink
    /// behind it that would answer.
    #[tokio::test]
    async fn a_node_reattached_during_a_hook_is_sent_nothing() {
        let w = playing(Ack::Reply).await;
        let (replacement, mut replacement_rx) = mpsc::channel(8);
        let kernel = w.d.kernel().clone();
        w.before_tool(move || {
            attach(&kernel, NODE, "one", replacement.clone());
            Box::pin(async {})
        }).await;
        let result = w.play(SHORT).await;
        w.assert_refused(result, "provider changed");
        assert!(replacement_rx.try_recv().is_err(), "the replacement is sent nothing");
        assert!(w.events().is_empty(), "nor is the original: {:?}", w.events());
    }

    #[tokio::test]
    async fn a_node_detached_or_doubled_during_a_hook_is_sent_nothing() {
        for doubled in [false, true] {
            let w = playing(Ack::Reply).await;
            let (kernel, attach_id) = (w.d.kernel().clone(), w.node.attach_id);
            w.before_tool(move || {
                if doubled {
                    attach(&kernel, NODE, "two", mpsc::channel(8).0);
                } else {
                    assert!(kernel.audio_nodes().write().detach_attachment("one", attach_id));
                }
                Box::pin(async {})
            }).await;
            let result = w.play(SHORT).await;
            w.assert_refused(result, "missing or ambiguous provider");
            assert!(w.events().is_empty(), "{:?}", w.events());
        }
    }

    // ── what changed after the last await ───────────────────────────────────

    /// Each change commits to the database without telling the broker's cache.
    #[tokio::test]
    async fn authority_lost_before_the_send_plays_nothing() {
        type Change = fn(&Kernel, kaijutsu_types::ContextId, PrincipalId);
        let changes: [(&str, Change, &str); 5] = [
            ("binding deleted", |kernel, context, _| {
                assert!(kernel.kernel_db().lock().delete_context_binding(context).unwrap());
            }, "capability allow-set"),
            ("named grant replaced by a wildcard", |kernel, context, _| {
                let mut star = ContextToolBinding::new();
                star.grant(Capability::AllInstances);
                kernel.kernel_db().lock().upsert_context_binding(context, &star).unwrap();
            }, "capability allow-set"),
            ("context archived", |kernel, context, _| {
                assert!(kernel.kernel_db().lock().archive_context(context).unwrap());
            }, "context is not live"),
            ("context concluded", |kernel, context, _| {
                assert!(kernel.kernel_db().lock().conclude_context(context).unwrap());
            }, "context is not live"),
            ("performer retired", |kernel, _, actor| {
                assert!(kernel.kernel_db().lock().retire_character(actor, 1).unwrap());
            }, "not a live character"),
        ];
        // Report every change that got through, not only the first.
        let mut wrong = Vec::new();
        for (what, change, reason) in changes {
            let w = playing(Ack::Reply).await;
            let (kernel, inv) = (w.d.kernel().clone(), w.ctx.inv.clone());
            w.once_planned(move || change(&kernel, inv.context_id.unwrap(), inv.actor_id));
            match w.play(SHORT).await {
                Err(error) if error.to_string().contains(reason) && w.events().is_empty() => {}
                other => wrong.push(format!("{what}: {other:?}, sent {:?}", w.events())),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The grant the send reads is the stored one, and `*` is not it.
    #[tokio::test]
    async fn only_a_stored_named_grant_allows_the_tool() {
        let w = playing(Ack::Reply).await;
        let context = w.ctx.inv.context_id.unwrap();
        let instance = InstanceId::new(PerformServer::INSTANCE);
        let stored = || w.d.kernel().kernel_db().lock().binding_read(context).unwrap().binding.expect("a stored binding");
        assert!(stored().allows_tool(&instance, PerformServer::TOOL), "the fixture's named grant is stored");

        let mut star = ContextToolBinding::new();
        star.grant(Capability::AllInstances);
        w.d.kernel().broker().set_binding(context, star).await.unwrap();
        assert!(stored().allows_tool(&InstanceId::new("builtin.file"), "read"), "the wildcard is stored");
        assert!(!stored().allows_tool(&instance, PerformServer::TOOL));
        let result = w.play(SHORT).await;
        w.assert_refused(result, "capability allow-set");
        assert!(w.events().is_empty(), "{:?}", w.events());

        let mut named = ContextToolBinding::new();
        named.grant(Capability::Instance(instance));
        w.d.kernel().broker().set_binding(context, named).await.unwrap();
        w.play(SHORT).await.expect("the named grant plays, and the refusal left the consent unspent");
    }

    #[tokio::test]
    async fn a_node_detached_before_the_send_is_sent_nothing() {
        let w = playing(Ack::Reply).await;
        let (kernel, attach_id) = (w.d.kernel().clone(), w.node.attach_id);
        w.once_planned(move || assert!(kernel.audio_nodes().write().detach_attachment("one", attach_id)));
        let result = w.play(SHORT).await;
        w.assert_refused(result, "missing or ambiguous provider");
        assert!(w.events().is_empty(), "{:?}", w.events());
    }

    /// Notation planned for one consent is not played on the next one.
    #[tokio::test]
    async fn a_consent_replaced_while_planning_is_not_spent() {
        let w = playing(Ack::Reply).await;
        let (server, inv, node, sender) = (w.server.clone(), w.ctx.inv.clone(), w.node.clone(), w.sender.clone());
        w.once_planned(move || {
            assert!(server.consent.try_lock().is_some(), "planning holds no lock");
            assert!(server.issue(|lease| Consent::new(
                lease, &inv, &node, sender, routes(7)[0].pin(), "lead", 10, 80, ScopeId(1), Instant::now(),
            )));
        });
        let result = w.play(SHORT).await;
        w.assert_refused(result, "consent changed");
        assert!(w.events().is_empty(), "{:?}", w.events());
        w.play(SHORT).await.expect("the new consent is unspent");
    }

    /// A revoke, retirement, detach or reattach needs one of these locks, so
    /// it lands before the checks or after the note is queued.
    #[tokio::test]
    async fn the_checks_hold_until_the_note_is_queued() {
        let w = playing(Ack::Reply).await;
        let free: Arc<Mutex<Option<[bool; 2]>>> = Arc::default();
        let (kernel, seen) = (w.d.kernel().clone(), free.clone());
        *w.server.seams.checked.lock() = Some(Box::new(move || {
            let database = kernel.kernel_db().try_lock().is_some();
            let registry = kernel.audio_nodes().try_write().is_some();
            *seen.lock() = Some([database, registry]);
        }));
        w.play(SHORT).await.unwrap();
        assert_eq!(*free.lock(), Some([false, false]), "[database, registry] free just before the send");
        assert!(w.d.kernel().kernel_db().try_lock().is_some(), "released after the send");
        assert!(w.d.kernel().audio_nodes().try_write().is_some(), "released after the send");
    }

    // ── what the node answered ──────────────────────────────────────────────

    #[tokio::test]
    async fn a_matching_acknowledgement_lets_the_note_run_to_its_deadline() {
        let w = playing(Ack::Reply).await;
        let result = w.play(SHORT).await.unwrap();
        assert_eq!(reason(&result), "deadline");
        assert_eq!(w.events(), [request("perform_note"), sent(7, ON), sent(7, OFF), request("perform_end")]);
    }

    /// The note is on, and the answer does not say so.
    async fn assert_unknown_and_ended(ack: Ack) {
        let w = playing(ack).await;
        let error = w.play(LONG).await.expect_err("no acknowledgement of this note").to_string();
        assert!(error.contains("whether the note sounded is unknown"), "{error}");
        w.assert_ended_early().await;
        let error = w.play(SHORT).await.expect_err("no retry").to_string();
        assert!(error.contains("no matching session consent"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_forward_after_note_on_is_not_a_refusal() {
        assert_unknown_and_ended(Ack::ForwardFails).await;
    }

    #[tokio::test]
    async fn an_acknowledgement_of_another_lease_does_not_count() {
        assert_unknown_and_ended(Ack::WrongLease).await;
    }

    #[tokio::test]
    async fn an_acknowledgement_of_another_scope_does_not_count() {
        assert_unknown_and_ended(Ack::WrongScope).await;
    }

    #[tokio::test]
    async fn an_empty_acknowledgement_does_not_count() {
        assert_unknown_and_ended(Ack::Empty).await;
    }

    #[tokio::test]
    async fn a_refusal_by_the_sink_says_nothing_sounded() {
        let w = playing(Ack::Reply).await;
        *w.routes.lock() = routes(8);
        let error = w.play(SHORT).await.expect_err("the sink refuses").to_string();
        assert!(error.contains("nothing sounded") && error.contains("replugged"), "{error}");
        assert!(!error.contains("unknown"), "{error}");
        assert!(w.midi().is_empty(), "{:?}", w.midi());
    }

    /// The sink reads the request late and the lease expiry cuts the note.
    #[tokio::test]
    async fn a_note_cut_short_is_reported_by_its_requested_hold() {
        let mut w = world(8).await;
        w.start_sink(Ack::After(Duration::from_millis(1300)), true);
        // 2.5 s of lease for a 1.5 s note that starts 1.3 s late.
        assert!(w.consent(7, Instant::now() - (MAX_LEASE_LIFETIME - Duration::from_millis(2500))));
        let result = w.play(LONG).await.unwrap();
        let at: Vec<Instant> = w.log.lock().iter()
            .filter(|(_, e)| matches!(e, Event::Sent { .. })).map(|(at, _)| *at).collect();
        assert_eq!(w.midi(), [sent(7, ON), sent(7, OFF)]);
        assert!(at[1] - at[0] < Duration::from_millis(1400), "cut by the lease: {:?}", at[1] - at[0]);
        assert_eq!(reason(&result), "deadline");
        let structured = result.structured.as_ref().unwrap();
        assert_eq!(structured["requested_hold_ms"], json!(1500), "{structured}");
        let text = format!("{:?}", result.content);
        assert!(text.contains("requested hold 1500 ms") && !text.contains("for 1500 ms"), "{text}");
    }

    // ── who and what ────────────────────────────────────────────────────────

    /// Consent and binding are in order, but someone else performs here.
    #[tokio::test]
    async fn an_actor_who_is_not_the_performer_plays_nothing() {
        let mut w = world(8).await;
        w.start_sink(Ack::Reply, true);
        w.ctx.inv.actor_id = character(w.d.kernel(), "visitor");
        assert!(w.consent(7, Instant::now()));
        let result = w.play(SHORT).await;
        w.assert_refused(result, "not the context's performer");
        assert!(w.events().is_empty(), "{:?}", w.events());
    }

    #[tokio::test]
    async fn another_actor_or_context_cannot_spend_the_consent() {
        let w = playing(Ack::Reply).await;
        let mut actor = w.ctx.clone();
        actor.inv.actor_id = character(w.d.kernel(), "visitor");
        let mut elsewhere = w.ctx.clone();
        let other = register_context_with_model(&w.d, Some("elsewhere"), None, w.ctx.inv.actor_id, &[]);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Instance(InstanceId::new(PerformServer::INSTANCE)));
        w.d.kernel().broker().set_binding(other, binding).await.unwrap();
        elsewhere.inv.context_id = Some(other);
        for ctx in [actor, elsewhere] {
            let result = w.call(json!({ "abc": SHORT }), &ctx, CancellationToken::new()).await;
            w.assert_refused(result, "no matching session consent");
        }
        w.play(SHORT).await.expect("the owner still can");
    }

    #[tokio::test]
    async fn another_session_or_requester_cannot_spend_the_consent() {
        let w = playing(Ack::Reply).await;
        let mut session = w.ctx.clone();
        session.inv.session_id = SessionId::new();
        let mut requester = w.ctx.clone();
        requester.inv.principal_id = PrincipalId::new();
        for ctx in [session, requester] {
            let result = w.call(json!({ "abc": SHORT }), &ctx, CancellationToken::new()).await;
            w.assert_refused(result, "no matching session consent");
        }
        w.play(SHORT).await.expect("the owner still can");
    }

    #[tokio::test]
    async fn refused_notation_or_arguments_leave_the_consent_unspent() {
        let w = playing(Ack::Reply).await;
        let tune = |voice: &str, body: &str| format!("X:1\nT:t\nV:{voice}\nM:4/4\nL:1/4\nQ:1/4=600\nK:C\n{body}|\n");
        for (abc, reason) in [
            (tune("lead", "CD"), "exactly one note"),
            (tune("lead", "[CE]"), "exactly one note"),
            (tune("lead", "zC"), "starts at once"),
            (tune("bass", "C"), "no explicit channel"),
        ] {
            let result = w.play(&abc).await;
            w.assert_refused(result, reason);
        }
        for extra in ["channel", "device", "velocity"] {
            let mut arguments = json!({ "abc": SHORT });
            arguments[extra] = json!(1);
            let result = w.call(arguments, &w.ctx, CancellationToken::new()).await;
            w.assert_refused(result, "unknown field");
        }
        assert!(w.events().is_empty(), "no request reached the node: {:?}", w.events());
        w.play(SHORT).await.expect("the consent is still there");
    }

    /// The second issuer starts while the first is still building its consent.
    #[tokio::test]
    async fn racing_issuers_leave_the_newer_consent_installed() {
        let w = world(8).await;
        let build = |lease| Consent::new(lease, &w.ctx.inv, &w.node, w.sender.clone(), routes(7)[0].pin(), "lead", 10, 80, ScopeId(1), Instant::now());
        let (mut first, mut second) = (None, None);
        std::thread::scope(|threads| {
            let (building, started) = std::sync::mpsc::channel();
            let (server, build, second) = (&w.server, &build, &mut second);
            threads.spawn(move || {
                started.recv().unwrap();
                server.issue(|lease| { *second = Some(lease); build(lease) });
            });
            server.issue(|lease| {
                first = Some(lease);
                building.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                build(lease)
            });
        });
        assert!(first < second);
        assert_eq!(w.server.consent.lock().as_ref().map(|consent| consent.lease), second);
    }

    #[test]
    fn leases_increase() {
        // `issue` needs no kernel; a dead one is enough.
        let server = PerformServer {
            instance_id: InstanceId::new(PerformServer::INSTANCE),
            kernel: Weak::new(),
            consent: Mutex::new(None),
            last_lease: Mutex::new(0),
            seams: Seams::default(),
            notif_tx: broadcast::channel(1).0,
        };
        let mut leases = Vec::new();
        for _ in 0..100 {
            server.issue(|lease| { leases.push(lease); None });
        }
        assert!(leases.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
