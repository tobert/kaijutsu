//! Bounded RAM reservations and pull transfer for retained MIDI and PCM windows.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use kaijutsu_cas::ContentHash;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capture_export::{MAX_ARTIFACT_BYTES as MAX_TAKE_BYTES, PreparedCapture};

/// Takes held in RAM at once. A snapshot asks for every part together so
/// each source is cut before its history moves on: 5 min of one 48 kHz
/// stereo input is about 8 parts of up to 16 MiB, plus one per MIDI source.
const MAX_TAKES: usize = 48;
const MAX_RECORDS: usize = 128;
const MAX_FUTURE_HEAD: Duration = Duration::from_millis(50);
/// RAM held by protected takes. Each reserves a whole artifact until it is
/// encoded, so this bounds the copy a snapshot makes of the history.
const MAX_POOL_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum KeepTransfer {
    #[serde(rename = "pull-v1")]
    PullV1,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeepRequest {
    transfer: KeepTransfer,
    pub id: Uuid,
    pub attempt: Uuid,
    pub source: String,
    pub generation: Uuid,
    pub seconds: u32,
    /// An absolute window on the kernel clock, so a snapshot takes the same
    /// moment from every source. Absent: the `seconds` before the head.
    #[serde(default)]
    pub window: Option<KeepWindow>,
}

/// `[start, end)` in kernel epoch nanoseconds.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeepWindow {
    pub start_epoch_ns: u64,
    pub end_epoch_ns: u64,
}

/// A read-only look at retained MIDI, in kernel epoch nanoseconds. Unlike a
/// keep it reserves no take RAM and returns its result inline.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MidiWindowRequest {
    pub source: String,
    pub start_ns: u64,
    pub end_ns: u64,
    /// Channel-message kinds to return, as status high nibbles (0x8 note-off,
    /// 0x9 note-on, 0xB control change, ...). Applied before the cap, so a clock
    /// leader's stream cannot push a phrase past it. Realtime and system
    /// messages (0xF0..=0xFF) are dropped whenever this is given. Absent: all.
    #[serde(default)]
    pub kinds: Option<Vec<u8>>,
}

/// The longest window `midi_window` serves, in seconds.
const MIDI_WINDOW_MAX_SECONDS: u64 = 120;
/// The most events, and MIDI bytes, one `midi_window` reply carries. A reply
/// past either is refused, not truncated: a cut phrase reads as a different one.
const MIDI_WINDOW_MAX_EVENTS: usize = 4096;
const MIDI_WINDOW_MAX_BYTES: usize = 64 * 1024;

/// The longest window one keep may name (a snapshot splits longer ones).
const MAX_WINDOW_SECONDS: u64 = 3600;

/// The local instant of kernel epoch `epoch_ns`, given that `captured_at`
/// was `kernel_now_ns` on the kernel clock.
fn local_instant(captured_at: std::time::Instant, kernel_now_ns: u64, epoch_ns: u64) -> Option<std::time::Instant> {
    if epoch_ns <= kernel_now_ns {
        captured_at.checked_sub(std::time::Duration::from_nanos(kernel_now_ns - epoch_ns))
    } else {
        captured_at.checked_add(std::time::Duration::from_nanos(epoch_ns - kernel_now_ns))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TakeState { Preparing, Ready, Failed, Cancelling, Cancelled, Released }

#[derive(Clone, Debug, Serialize)]
struct TakeStatus {
    transfer: KeepTransfer,
    id: Uuid,
    attempt: Uuid,
    state: TakeState,
    bytes: usize,
    hash: Option<ContentHash>,
    error: Option<String>,
    protection: &'static str,
    mime: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepId { id: Uuid }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepRead { id: Uuid, attempt: Uuid, hash: ContentHash, offset: usize, length: usize }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepRelease { id: Uuid, attempt: Uuid, hash: ContentHash }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepRetry { id: Uuid, previous_attempt: Uuid, attempt: Uuid }

struct Take {
    request: KeepRequest,
    status: TakeStatus,
    payload: Option<PreparedCapture>,
    charge: usize,
    previous_attempt: Option<Uuid>,
}

impl Take {
    fn discard(&mut self) {
        self.payload = None;
        self.charge = 0;
        self.status.protection = "none";
    }

    fn cancelled(&mut self) {
        self.discard();
        self.status.state = TakeState::Cancelled;
        self.status.bytes = 0;
        self.status.hash = None;
        self.status.error = None;
    }

    fn cancel(&mut self) {
        match self.status.state {
            TakeState::Preparing | TakeState::Cancelling => self.status.state = TakeState::Cancelling,
            TakeState::Released => {} // CAS already accepted this take; preserve release replay.
            _ => self.cancelled(),
        }
    }

    fn finish(&mut self, result: Result<PreparedCapture, String>) {
        if self.status.state == TakeState::Cancelling {
            drop(result);
            self.cancelled();
            return;
        }
        debug_assert_eq!(self.status.state, TakeState::Preparing);
        match result {
            Ok(payload) => {
                self.status.bytes = payload.len();
                self.status.hash = Some(payload.hash.clone());
                self.charge = payload.len();
                self.payload = Some(payload);
                self.status.state = TakeState::Ready;
            }
            Err(error) => {
                self.discard();
                self.status.state = TakeState::Failed;
                self.status.error = Some(error);
            }
        }
    }
}

#[derive(Default)]
struct Pool {
    takes: BTreeMap<Uuid, Take>,
    // Cancel can arrive before the original keep. Remember those ids under
    // the same record cap and never evict charged work to make room.
    unknown_cancels: VecDeque<Uuid>,
    shutting_down: bool,
}

impl Pool {
    fn make_room(&mut self) -> Result<(), String> {
        if self.takes.len() + self.unknown_cancels.len() < MAX_RECORDS { return Ok(()); }
        if self.unknown_cancels.pop_front().is_some() { return Ok(()); }
        let old = self.takes.iter().find(|(_, take)| take.charge == 0).map(|(id, _)| *id)
            .ok_or("take status capacity exhausted")?;
        self.takes.remove(&old);
        Ok(())
    }

    fn reserve(&mut self, request: KeepRequest) -> Result<bool, String> {
        if self.shutting_down { return Err("capture is shutting down".into()); }
        if let Some(take) = self.takes.get(&request.id) {
            if take.request != request { return Err("keep id already belongs to a different request".into()); }
            return Ok(false);
        }
        if self.unknown_cancels.contains(&request.id) { return Err("keep was already cancelled".into()); }
        let active = self.takes.values().filter(|take| take.charge > 0).count();
        let bytes: usize = self.takes.values().map(|take| take.charge).sum();
        if active >= MAX_TAKES || bytes > MAX_POOL_BYTES - MAX_TAKE_BYTES {
            return Err("RAM take budget exhausted; release or cancel an existing take".into());
        }
        self.make_room()?;
        let mime = mime_for_source(&request.source);
        self.takes.insert(request.id, Take {
            status: TakeStatus { transfer: request.transfer, id: request.id, attempt: request.attempt, state: TakeState::Preparing,
                bytes: 0, hash: None, error: None, protection: "ram", mime },
            request, payload: None, charge: MAX_TAKE_BYTES, previous_attempt: None,
        });
        Ok(true)
    }

    fn get(&self, id: Uuid) -> Result<&Take, String> {
        self.takes.get(&id).ok_or_else(|| "unknown keep id; RAM takes do not survive daemon restart".into())
    }

    fn get_mut(&mut self, id: Uuid) -> Result<&mut Take, String> {
        self.takes.get_mut(&id).ok_or_else(|| "unknown keep id; RAM takes do not survive daemon restart".into())
    }

    fn cancel(&mut self, id: Uuid) -> Result<serde_json::Value, String> {
        if let Some(take) = self.takes.get_mut(&id) {
            take.cancel();
            return serde_json::to_value(&take.status).map_err(|e| e.to_string());
        }
        if !self.unknown_cancels.contains(&id) {
            self.make_room()?;
            self.unknown_cancels.push_back(id);
        }
        Ok(serde_json::json!({"transfer":KeepTransfer::PullV1,"id":id,"state":"cancelled","bytes":0,"protection":"none"}))
    }
}

fn mime_for_source(source: &str) -> &'static str {
    if source.starts_with("pcm:") {
        kaijutsu_audio::PCM_WAV_MIME
    } else {
        kaijutsu_audio::MIDI_HISTORY_MIME
    }
}

#[derive(Clone)]
pub struct CaptureControl {
    observation: Option<Arc<Mutex<crate::observer::Observation>>>,
    pcm: Arc<Mutex<crate::pcm_history::PcmHistoryStore>>,
    devices: Arc<Mutex<crate::device_supervisor::DevicesReport>>,
    pool: Arc<Mutex<Pool>>,
    node: String,
    instance: String,
    /// Read at keep time so the artifact carries the clock offset its window stamps used.
    clock: kaijutsu_client::KernelClockHandle,
    /// PCM keeps are published unless this node was started with
    /// `--hold-pcm-keep`. Keep requests reach a node only through the
    /// kernel's house-gated `kj audio keep` (the generic peer invoke was
    /// retired with wire 5), and the kernel verifies length, hash and a
    /// server-owned MIME before anything enters CAS.
    pcm_keep_enabled: bool,
}

impl CaptureControl {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_fixture_histories(
        node: &str,
        instance: &str,
        clock: kaijutsu_client::KernelClockHandle,
        observation: Arc<Mutex<crate::observer::Observation>>,
        pcm: Arc<Mutex<crate::pcm_history::PcmHistoryStore>>,
    ) -> Self {
        Self {
            observation: Some(observation),
            pcm,
            devices: Arc::new(Mutex::new(crate::device_supervisor::DevicesReport::default())),
            pool: Arc::new(Mutex::new(Pool::default())),
            node: node.into(),
            instance: instance.into(),
            clock,
            pcm_keep_enabled: true,
        }
    }

    pub fn new(engine: &crate::Engine, node: String, instance: String) -> Self {
        Self {
            observation: engine.observation.clone(),
            pcm: engine.pcm.clone(),
            devices: engine.devices.clone(),
            pool: Arc::new(Mutex::new(Pool::default())),
            node,
            instance,
            clock: engine.clock.clone(),
            pcm_keep_enabled: true,
        }
    }

    /// Refuse PCM keeps on this node (`--hold-pcm-keep`); MIDI keeps continue.
    pub fn hold_pcm_keep(mut self) -> Self {
        self.pcm_keep_enabled = false;
        self
    }

    pub fn shutdown(&self) {
        let mut pool = self.pool.lock().expect("take pool lock poisoned");
        pool.shutting_down = true;
        for take in pool.takes.values_mut() { take.cancel(); }
    }

    pub async fn handle(&self, action: &str, params: &[u8]) -> Result<Vec<u8>, String> {
        let value: serde_json::Value = match action {
            "inventory" => {
                let mut inventory = match &self.observation {
                    Some(observation) => observation.lock().expect("MIDI observation lock poisoned").inventory(),
                    None => serde_json::json!({"backend":"alsa","state":"disabled","ports":[],"sources":[]}),
                };
                let mut pcm = self
                    .pcm
                    .lock()
                    .expect("PCM observation lock poisoned")
                    .inventory_json(std::time::Instant::now());
                pcm["keep_available"] = self.pcm_keep_enabled.into();
                inventory["pcm"] = pcm;
                let devices = self.devices.lock().expect("devices report lock poisoned").clone();
                inventory["devices"] = serde_json::to_value(devices).map_err(|e| e.to_string())?;
                inventory["node"] = self.node.clone().into();
                inventory["instance"] = self.instance.clone().into();
                inventory["transfer"] = serde_json::to_value(KeepTransfer::PullV1).map_err(|e| e.to_string())?;
                inventory
            }
            "keep" => {
                let request: KeepRequest = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                validate_request(&request)?;
                self.keep(request)?
            }
            "midi_window" => {
                let request: MidiWindowRequest = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                self.midi_window(request).await?
            }
            "keep_status" => {
                let KeepId { id } = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                let pool = self.pool.lock().expect("take pool lock poisoned");
                serde_json::to_value(&pool.get(id)?.status).map_err(|e| e.to_string())?
            }
            "keep_cancel" => {
                let KeepId { id } = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                self.pool.lock().expect("take pool lock poisoned").cancel(id)?
            }
            "keep_read" => {
                let KeepRead { id, attempt, hash, offset, length } = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                let pool = self.pool.lock().expect("take pool lock poisoned");
                let take = pool.get(id)?;
                self.check_pcm_gate(&take.request.source)?;
                if take.status.state != TakeState::Ready || take.status.attempt != attempt || take.status.hash.as_ref() != Some(&hash) {
                    return Err("keep read requires the current ready attempt and hash".into());
                }
                // Copy only the requested range. No cloned artifact can outlive
                // the charge if a cancel or release lands after this reply.
                return take.payload.as_ref().ok_or("ready take has no protected bytes")?.read(offset, length);
            }
            "keep_release" => {
                let KeepRelease { id, attempt, hash } = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                let mut pool = self.pool.lock().expect("take pool lock poisoned");
                let take = pool.get_mut(id)?;
                if !matches!(take.status.state, TakeState::Ready | TakeState::Released)
                    || take.status.attempt != attempt || take.status.hash.as_ref() != Some(&hash)
                {
                    return Err("keep release requires the attempt and hash accepted by the kernel".into());
                }
                take.discard();
                take.status.state = TakeState::Released;
                serde_json::to_value(&take.status).map_err(|e| e.to_string())?
            }
            "keep_retry" => {
                let KeepRetry { id, previous_attempt, attempt } = serde_json::from_slice(params).map_err(|e| e.to_string())?;
                let mut pool = self.pool.lock().expect("take pool lock poisoned");
                let take = pool.get_mut(id)?;
                self.check_pcm_gate(&take.request.source)?;
                if take.status.state != TakeState::Ready || take.payload.is_none() {
                    return Err("only a ready take with protected bytes can be retried".into());
                }
                if take.status.attempt != attempt || take.previous_attempt != Some(previous_attempt) {
                    if take.status.attempt != previous_attempt || attempt == previous_attempt {
                        return Err("keep retry requires the current attempt and a new attempt".into());
                    }
                    take.previous_attempt = Some(previous_attempt);
                    take.status.attempt = attempt;
                }
                serde_json::to_value(&take.status).map_err(|e| e.to_string())?
            }
            _ => return Err(format!("unknown audio peer action '{action}'; use status, inventory, keep or keep_status")),
        };
        serde_json::to_vec(&value).map_err(|e| e.to_string())
    }

    fn check_pcm_gate(&self, source: &str) -> Result<(), String> {
        if source.starts_with("pcm:") && !self.pcm_keep_enabled {
            return Err("PCM keep export is disabled on this node (--hold-pcm-keep)".into());
        }
        Ok(())
    }

    fn keep(&self, request: KeepRequest) -> Result<serde_json::Value, String> {
        self.check_pcm_gate(&request.source)?;
        if !request.source.starts_with("pcm:") && self.observation.is_none() {
            return Err("MIDI is disabled".into());
        }
        let (inserted, status) = {
            let mut pool = self.pool.lock().expect("take pool lock poisoned");
            let inserted = pool.reserve(request.clone())?;
            (inserted, pool.get(request.id)?.status.clone())
        };
        if inserted {
            // Preparation and its charge belong to the reservation, not the
            // RPC waiter. Cancellation settles only after the worker returns.
            let owner = self.clone();
            tokio::spawn(async move { owner.prepare(request).await; });
        }
        serde_json::to_value(status).map_err(|e| e.to_string())
    }

    async fn prepare(&self, request: KeepRequest) {
        let result = if request.source.starts_with("pcm:") {
            self.prepare_pcm(&request).await
        } else {
            self.prepare_midi(&request).await
        };
        let mut pool = self.pool.lock().expect("take pool lock poisoned");
        pool.get_mut(request.id).expect("charged reservation cannot be evicted").finish(result);
    }

    async fn prepare_midi(&self, selection: &KeepRequest) -> Result<PreparedCapture, String> {
        let observation = self.observation.clone().ok_or("MIDI is disabled")?;
        let selection = selection.clone();
        let node = self.node.clone();
        let instance = self.instance.clone();
        let clock = self.clock.snapshot();
        tokio::task::spawn_blocking(move || {
            let captured_at = std::time::Instant::now();
            let kernel_now_ns = kernel_now_from_snapshot(kaijutsu_client::local_epoch_ns(), &clock);
            let (window, epoch) = {
                let mut observation = observation.lock().expect("MIDI observation lock poisoned");
                let (head, epoch) = observation.head.ok_or("MIDI input has not reported a complete read head")?;
                if head.elapsed() > std::time::Duration::from_secs(1) { return Err("MIDI read head is stale; input may not be keeping up".into()); }
                let window = match selection.window {
                    None => observation.history.keep(&selection.source, selection.generation, selection.seconds as f64, head)?,
                    Some(window) => {
                        let start = local_instant(captured_at, kernel_now_ns, window.start_epoch_ns)
                            .ok_or("MIDI window start is outside the local clock")?;
                        // The watermark head lags by up to its interval: an end
                        // just past it is the head.
                        let end = local_instant(captured_at, kernel_now_ns, window.end_epoch_ns)
                            .ok_or("MIDI window end is outside the local clock")?;
                        let end = if end > head && end.duration_since(head) <= crate::pcm_history::WINDOW_END_SLACK { head } else { end };
                        observation.history.keep_between(&selection.source, selection.generation, start, end, head)?
                    }
                };
                (window, epoch)
            };
            #[derive(Serialize)]
            struct Artifact {
                v: u32, kind: &'static str, request_id: Uuid, node: String, instance: String,
                window_end_ns: u64, window_start_ns: u64, clock: kaijutsu_audio::ClockSnapshot,
                window: crate::history::HistoryWindow,
            }
            let (window_start_ns, window_end_ns) = match selection.window {
                Some(w) => (w.start_epoch_ns, w.end_epoch_ns),
                None => (epoch.saturating_sub(selection.seconds as u64 * 1_000_000_000), epoch),
            };
            let artifact = Artifact { v: 1, kind: "midi-history", request_id: selection.id, node, instance,
                window_end_ns, window_start_ns, clock, window };
            let mut writer = LimitedWriter(Vec::new());
            serde_json::to_writer(&mut writer, &artifact).map_err(|e| e.to_string())?;
            PreparedCapture::new(writer.0.into())
        }).await.unwrap_or_else(|e| Err(format!("keep worker failed: {e}")))
    }

    /// The events of one MIDI source received in `[start_ns, end_ns)` on the
    /// kernel clock, inline. The history lock is held only to find the source
    /// and copy the window; an end just past the read head is the head.
    async fn midi_window(&self, request: MidiWindowRequest) -> Result<serde_json::Value, String> {
        if request.end_ns <= request.start_ns { return Err("MIDI window must end after it starts".into()); }
        if request.end_ns - request.start_ns > MIDI_WINDOW_MAX_SECONDS * 1_000_000_000 {
            return Err(format!("MIDI window is longer than the {MIDI_WINDOW_MAX_SECONDS} s a midi_window reply serves"));
        }
        if let Some(kinds) = &request.kinds
            && (kinds.is_empty() || kinds.iter().any(|k| !(0x8..=0xE).contains(k)))
        {
            return Err("midi_window kinds must be a non-empty list of status nibbles 8 to 14 (0xF system and realtime messages are never returned)".into());
        }
        let observation = self.observation.clone().ok_or("MIDI is disabled")?;
        let clock = self.clock.snapshot();
        tokio::task::spawn_blocking(move || {
            let captured_at = std::time::Instant::now();
            let kernel_now_ns = kernel_now_from_snapshot(kaijutsu_client::local_epoch_ns(), &clock);
            let mut observation = observation.lock().expect("MIDI observation lock poisoned");
            let (head, _) = observation.head.ok_or("MIDI input has not reported a complete read head")?;
            if head.elapsed() > std::time::Duration::from_secs(1) { return Err("MIDI read head is stale; input may not be keeping up".into()); }
            let sources = observation.history.inventory(head);
            let Some(status) = sources.iter().find(|s| s.address == request.source) else {
                let known: Vec<&str> = sources.iter().map(|s| s.address.as_str()).collect();
                return Err(format!("unknown MIDI source '{}'; this node holds: {}", request.source,
                    if known.is_empty() { "none".to_string() } else { known.join(", ") }));
            };
            let (generation, lost) = (status.generation, status.lost);
            let start = local_instant(captured_at, kernel_now_ns, request.start_ns)
                .ok_or("MIDI window start is outside the local clock")?;
            let end = local_instant(captured_at, kernel_now_ns, request.end_ns)
                .ok_or("MIDI window end is outside the local clock")?;
            let end = if end > head && end.duration_since(head) <= crate::pcm_history::WINDOW_END_SLACK { head } else { end };
            let window = observation.history.keep_between(&request.source, generation, start, end, head)?;
            drop(observation);
            let mut window = window;
            if let Some(kinds) = &request.kinds {
                let keep: Vec<bool> = window.events.iter()
                    .map(|e| e.bytes.first().is_some_and(|status| *status < 0xF0 && kinds.contains(&(status >> 4)))).collect();
                let mut flags = keep.iter();
                window.events.retain(|_| *flags.next().unwrap());
                let mut flags = keep.iter();
                window.event_elapsed_ns.retain(|_| *flags.next().unwrap());
            }
            let bytes: usize = window.events.iter().map(|e| e.bytes.len()).sum();
            if window.events.len() > MIDI_WINDOW_MAX_EVENTS || bytes > MIDI_WINDOW_MAX_BYTES {
                return Err(format!("MIDI window holds {} events, {bytes} bytes; a midi_window reply is capped at {MIDI_WINDOW_MAX_EVENTS} events and {MIDI_WINDOW_MAX_BYTES} bytes; ask for a shorter window",
                    window.events.len()));
            }
            // Event times on the kernel clock, from the node's monotonic
            // stamps relative to the window start, so a wall-clock step on
            // the node cannot move them.
            let at = |elapsed: u64| request.start_ns as i128 + (elapsed as i128 - window.start_elapsed_ns as i128);
            let events: Vec<_> = window.events.iter().zip(&window.event_elapsed_ns)
                .map(|(e, elapsed)| serde_json::json!({"epoch_ns": at(*elapsed).max(0) as u64, "bytes": e.bytes}))
                .collect();
            Ok(serde_json::json!({
                "source": request.source, "generation": generation, "lost": lost,
                "start_ns": request.start_ns, "end_ns": at(window.end_elapsed_ns).max(0) as u64,
                "events": events,
            }))
        }).await.unwrap_or_else(|e| Err(format!("midi_window worker failed: {e}")))
    }

    async fn prepare_pcm(&self, selection: &KeepRequest) -> Result<PreparedCapture, String> {
        let pcm = self.pcm.clone();
        let selection = selection.clone();
        let node = self.node.clone();
        let instance = self.instance.clone();
        let clock = self.clock.clone();
        tokio::task::spawn_blocking(move || {
            let captured_at = std::time::Instant::now();
            let local_epoch = kaijutsu_client::local_epoch_ns();
            let clock_snapshot = clock.snapshot();
            let kernel_now_ns = kernel_now_from_snapshot(local_epoch, &clock_snapshot);
            // Snapshot and copy the bounded window under the history lock, then
            // release it before remapping and encoding so other inputs/queues
            // keep draining.
            let (mut snapshot, head_at, head_frame) = {
                let mut store = pcm.lock().expect("PCM observation lock poisoned");
                let head = store
                    .head(&selection.source)
                    .ok_or("PCM input has not reported a complete read head")?;
                if head.at > captured_at + MAX_FUTURE_HEAD {
                    return Err("PCM read head is in the future; input timestamps are invalid".into());
                }
                if store.head_is_stale(&selection.source, captured_at) {
                    return Err("PCM read head is stale; input may not be keeping up".into());
                }
                let snapshot = match selection.window {
                    None => store.keep(&selection.source, selection.generation, f64::from(selection.seconds), head.at)?,
                    Some(window) => {
                        let start = local_instant(captured_at, kernel_now_ns, window.start_epoch_ns)
                            .ok_or("PCM window start is outside the local clock")?;
                        let end = local_instant(captured_at, kernel_now_ns, window.end_epoch_ns)
                            .ok_or("PCM window end is outside the local clock")?;
                        store.keep_between(&selection.source, selection.generation, start, end, captured_at)?
                    }
                };
                (snapshot, head.at, head.frame)
            };
            remap_window_to_kernel_time(&mut snapshot.window, head_frame, head_at, captured_at, kernel_now_ns, snapshot.drift_ppb);
            let bytes = encode_pcm_artifact(&selection, &node, &instance, clock_snapshot, &snapshot)?;
            PreparedCapture::new(bytes.into())
        }).await.unwrap_or_else(|e| Err(format!("keep worker failed: {e}")))
    }
}

/// Convert a local wallclock timestamp using the same ClockSnapshot recorded
/// in the manifest, so the snapshot offset and window epoch cannot diverge if
/// a ping sample lands between separate clock handle reads.
fn kernel_now_from_snapshot(local_epoch_ns: u64, snapshot: &kaijutsu_audio::ClockSnapshot) -> u64 {
    match snapshot.offset_ns {
        Some(offset) => local_epoch_ns.saturating_add_signed(offset),
        None => local_epoch_ns,
    }
}

/// Re-anchor the frame window to kernel time using local monotonic capture
/// truth, the fitted device drift and the current kernel clock model at keep
/// time. A late clock-offset sample therefore updates the exported mapping
/// and uncertainty together.
fn remap_window_to_kernel_time(
    window: &mut kaijutsu_audio::PcmWindow,
    head_frame: u64,
    head_at: std::time::Instant,
    captured_at: std::time::Instant,
    kernel_now_ns: u64,
    drift_ppb: i64,
) {
    let elapsed_ns = captured_at
        .saturating_duration_since(head_at)
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64;
    let head_kernel_ns = kernel_now_ns.saturating_sub(elapsed_ns);
    // The head frame is the one observed at `head_at`; a window that ends
    // before the head (an absolute or past window) is placed back from it.
    if let Ok(map) = kaijutsu_audio::PcmTimeMap::new(
        window.format.sample_rate,
        head_frame,
        head_kernel_ns,
    )
    .and_then(|map| map.with_drift_ppb(drift_ppb))
    {
        window.time_map = map.rebase(window.start_frame);
    }
}

fn encode_pcm_artifact(
    selection: &KeepRequest,
    node: &str,
    instance: &str,
    clock: kaijutsu_audio::ClockSnapshot,
    snapshot: &crate::pcm_history::PcmSnapshot,
) -> Result<Vec<u8>, String> {
    let window = &snapshot.window;
    #[derive(Serialize)]
    struct PcmArtifact<'a> {
        v: u32,
        kind: &'static str,
        mime: &'static str,
        request_id: Uuid,
        node: &'a str,
        instance: &'a str,
        source: &'a str,
        generation: Uuid,
        format: kaijutsu_audio::PcmFormat,
        requested_seconds: u32,
        window_start_frame: u64,
        window_end_frame: u64,
        frames: u64,
        window_start_ns: u64,
        window_end_ns: u64,
        anchor_epoch_ns: u64,
        time_map: kaijutsu_audio::PcmTimeMap,
        clock: kaijutsu_audio::ClockSnapshot,
        gaps: Vec<serde_json::Value>,
        stream_gaps: u64,
        stream_lost_frames: u64,
        stream_lost_frames_estimated: u64,
        stream_loss_unknown: u64,
    }
    let artifact = PcmArtifact {
        v: kaijutsu_audio::PCM_MANIFEST_VERSION,
        kind: "pcm-wav",
        mime: kaijutsu_audio::PCM_WAV_MIME,
        request_id: selection.id,
        node,
        instance,
        source: &selection.source,
        generation: selection.generation,
        format: window.format,
        requested_seconds: selection.seconds,
        window_start_frame: window.start_frame,
        window_end_frame: window.end_frame,
        frames: window.frames(),
        window_start_ns: window.start_epoch_ns(),
        window_end_ns: window.end_epoch_ns(),
        anchor_epoch_ns: window.time_map.anchor.epoch_ns,
        time_map: window.time_map,
        clock,
        gaps: Vec::new(),
        stream_gaps: snapshot.stream_gaps,
        stream_lost_frames: snapshot.stream_lost_frames,
        stream_lost_frames_estimated: snapshot.stream_lost_frames_estimated,
        stream_loss_unknown: snapshot.stream_loss_unknown,
    };
    let manifest = serde_json::to_vec(&artifact).map_err(|e| e.to_string())?;
    kaijutsu_audio::encode_pcm_wav(window, &manifest, MAX_TAKE_BYTES as u64)
        .map_err(|e| e.to_string())
}

fn validate_request(request: &KeepRequest) -> Result<(), String> {
    match request.window {
        None if !(1..=60).contains(&request.seconds) => return Err("keep seconds must be 1–60".into()),
        None => {}
        Some(window) => {
            if window.end_epoch_ns <= window.start_epoch_ns { return Err("keep window must end after it starts".into()); }
            if window.end_epoch_ns - window.start_epoch_ns > MAX_WINDOW_SECONDS * 1_000_000_000 {
                return Err(format!("keep window is longer than {MAX_WINDOW_SECONDS} s"));
            }
        }
    }
    if request.source.len() > 256 { return Err("source address is too long".into()); }
    Ok(())
}

struct LimitedWriter(Vec<u8>);
impl std::io::Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_TAKE_BYTES.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other("encoded take exceeds 16 MiB; request a shorter window"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> KeepRequest {
        KeepRequest { transfer: KeepTransfer::PullV1, id: Uuid::new_v4(), attempt: Uuid::new_v4(),
            source: "24:0".into(), generation: Uuid::new_v4(), seconds: 10, window: None }
    }

    #[test]
    fn a_window_request_is_validated_and_may_exceed_sixty_seconds() {
        let mut request = request();
        request.seconds = 300;
        assert!(validate_request(&request).is_err(), "a relative keep stays at most 60 s");
        request.window = Some(KeepWindow { start_epoch_ns: 1_000_000_000, end_epoch_ns: 301_000_000_000 });
        validate_request(&request).unwrap();
        request.window = Some(KeepWindow { start_epoch_ns: 5, end_epoch_ns: 5 });
        assert!(validate_request(&request).is_err());
        request.window = Some(KeepWindow { start_epoch_ns: 0, end_epoch_ns: (MAX_WINDOW_SECONDS + 1) * 1_000_000_000 });
        assert!(validate_request(&request).is_err());
        let mut wire = serde_json::json!({
            "transfer": "pull-v1", "id": request.id, "attempt": request.attempt, "source": "pcm:mic",
            "generation": request.generation, "seconds": 10, "window": {"start_epoch_ns": 1, "end_epoch_ns": 2},
        });
        let parsed: KeepRequest = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(parsed.window, Some(KeepWindow { start_epoch_ns: 1, end_epoch_ns: 2 }));
        wire["upload_path"] = "/work/capture.json".into();
        assert!(serde_json::from_value::<KeepRequest>(wire).is_err());
    }

    #[test]
    fn local_instant_maps_kernel_epochs_both_ways() {
        let at = std::time::Instant::now();
        assert_eq!(local_instant(at, 10_000_000_000, 9_000_000_000), Some(at - std::time::Duration::from_secs(1)));
        assert_eq!(local_instant(at, 10_000_000_000, 10_500_000_000), Some(at + std::time::Duration::from_millis(500)));
    }

    #[test]
    fn duplicate_keep_reserves_only_once_and_changed_request_fails() {
        let mut pool = Pool::default();
        let mut request = request();
        assert!(pool.reserve(request.clone()).unwrap());
        assert!(!pool.reserve(request.clone()).unwrap());
        request.seconds += 1;
        assert!(pool.reserve(request).is_err());
    }

    #[test]
    fn preparing_requests_are_charged_before_allocating_snapshots() {
        let mut pool = Pool::default();
        // Each reservation is charged a whole artifact before it allocates.
        let fits = MAX_TAKES.min(MAX_POOL_BYTES / MAX_TAKE_BYTES);
        assert!(fits >= 10, "a 5 min snapshot of one input and its MIDI fits at once");
        for _ in 0..fits { pool.reserve(request()).unwrap(); }
        assert!(pool.reserve(request()).is_err());
    }

    #[test]
    fn small_ready_artifacts_still_count_against_the_active_take_limit() {
        let mut pool = Pool::default();
        for _ in 0..MAX_TAKES {
            let take = request();
            pool.reserve(take.clone()).unwrap();
            pool.get_mut(take.id).unwrap().finish(PreparedCapture::new(Arc::from(&b"take"[..])));
        }
        assert!(pool.reserve(request()).unwrap_err().contains("budget exhausted"));
    }

    #[test]
    fn cancel_tombstones_are_bounded_and_do_not_evict_a_charged_reservation() {
        let mut pool = Pool::default();
        let active = request();
        pool.reserve(active.clone()).unwrap();
        for _ in 0..MAX_RECORDS { pool.cancel(Uuid::new_v4()).unwrap(); }
        let late = request();
        for _ in 0..2 { assert_eq!(pool.cancel(late.id).unwrap()["state"], "cancelled"); }
        assert_eq!(pool.unknown_cancels.len() + pool.takes.len(), MAX_RECORDS);
        assert_eq!(pool.get(active.id).unwrap().charge, MAX_TAKE_BYTES);
        assert!(pool.reserve(late).unwrap_err().contains("already cancelled"));
    }

    fn controller() -> CaptureControl {
        CaptureControl {
            observation: None,
            pcm: Arc::new(Mutex::new(crate::pcm_history::PcmHistoryStore::default())),
            devices: Default::default(),
            pool: Arc::new(Mutex::new(Pool::default())),
            node: "audio/test".into(),
            instance: "test".into(),
            clock: kaijutsu_client::KernelClockHandle::new(),
            pcm_keep_enabled: false,
        }
    }

    fn ready(control: &CaptureControl, request: &KeepRequest, bytes: Arc<[u8]>) {
        let mut pool = control.pool.lock().unwrap();
        pool.reserve(request.clone()).unwrap();
        pool.get_mut(request.id).unwrap().finish(PreparedCapture::new(bytes));
    }

    async fn command(control: &CaptureControl, action: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let reply = control.handle(action, &serde_json::to_vec(&params).unwrap()).await?;
        Ok(serde_json::from_slice(&reply).unwrap())
    }

    #[tokio::test]
    async fn retry_rotates_the_read_and_release_tuple_without_reencoding() {
        let mut control = controller();
        control.observation = Some(Arc::new(Mutex::new(crate::observer::Observation::new())));
        let request = request();
        let bytes: Arc<[u8]> = Arc::from(&[0, 200, 1, 255][..]);
        let hash = ContentHash::from_data(&bytes);
        let retained = Arc::downgrade(&bytes);
        ready(&control, &request, bytes);
        let id = request.id;
        let old = request.attempt;
        let attempt = Uuid::new_v4();
        let retry = serde_json::json!({"id":id,"previous_attempt":old,"attempt":attempt});
        for _ in 0..2 {
            let status = command(&control, "keep_retry", retry.clone()).await.unwrap();
            assert_eq!(status["transfer"], "pull-v1");
            assert_eq!(status["state"], "ready");
            assert_eq!(status["attempt"], attempt.to_string());
            assert_eq!(status["hash"], hash.as_str());
            assert_eq!(status["bytes"], 4);
        }
        let replay = command(&control, "keep", serde_json::to_value(&request).unwrap()).await.unwrap();
        assert_eq!(replay["attempt"], attempt.to_string());
        assert_eq!(replay["state"], "ready");
        for (candidate, read_hash) in [(old, hash.clone()), (attempt, ContentHash::from_data(b"wrong"))] {
            let read = serde_json::to_vec(&serde_json::json!({"id":id,"attempt":candidate,"hash":read_hash,"offset":1,"length":2})).unwrap();
            assert!(control.handle("keep_read", &read).await.is_err());
            let release = serde_json::json!({"id":id,"attempt":candidate,"hash":read_hash});
            assert!(command(&control, "keep_release", release).await.is_err());
        }
        let read = serde_json::to_vec(&serde_json::json!({"id":id,"attempt":attempt,"hash":hash,"offset":1,"length":2})).unwrap();
        assert_eq!(control.handle("keep_read", &read).await.unwrap(), [200, 1]);
        assert_eq!(control.pool.lock().unwrap().get(id).unwrap().charge, 4);
        let release = serde_json::json!({"id":id,"attempt":attempt,"hash":hash});
        for _ in 0..2 {
            let status = command(&control, "keep_release", release.clone()).await.unwrap();
            assert_eq!(status["state"], "released");
            assert_eq!(status["bytes"], 4);
            assert_eq!(status["hash"], hash.as_str());
            assert_eq!(status["protection"], "none");
        }
        let cancelled = command(&control, "keep_cancel", serde_json::json!({"id":id})).await.unwrap();
        assert_eq!(cancelled["state"], "released");
        assert!(retained.upgrade().is_none(), "release must actually drop the artifact");
        assert!(control.handle("keep_read", &read).await.is_err());
        assert!(command(&control, "keep_retry", retry).await.is_err());
    }

    #[test]
    fn cancelled_preparation_discards_success_instead_of_publishing_ready() {
        let mut pool = Pool::default();
        let take = request();
        pool.reserve(take.clone()).unwrap();
        assert_eq!(pool.cancel(take.id).unwrap()["state"], "cancelling");
        let bytes: Arc<[u8]> = Arc::from(&b"take"[..]);
        let retained = Arc::downgrade(&bytes);
        pool.get_mut(take.id).unwrap().finish(PreparedCapture::new(bytes));
        let take = pool.get(take.id).unwrap();
        assert_eq!(take.status.state, TakeState::Cancelled);
        assert!(take.status.hash.is_none());
        assert_eq!(take.charge, 0);
        assert!(retained.upgrade().is_none());
    }

    async fn settled_after_prepare(control: &CaptureControl, id: Uuid) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = command(control, "keep_status", serde_json::json!({"id":id})).await.unwrap();
                if !matches!(status["state"].as_str(), Some("preparing" | "cancelling")) { break status; }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.unwrap()
    }

    #[tokio::test]
    async fn cancel_retains_preparation_charge_until_worker_finishes_even_on_error() {
        let mut control = controller();
        let observation = Arc::new(Mutex::new(crate::observer::Observation::new()));
        control.observation = Some(observation.clone());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
        let blocker = std::thread::spawn(move || {
            let _guard = observation.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = unlock_rx.recv();
        });
        locked_rx.recv().unwrap();
        let request = request();
        let keep = serde_json::to_value(&request).unwrap();
        let status = command(&control, "keep", keep.clone()).await.unwrap();
        assert_eq!(status["state"], "preparing");
        let cancel = serde_json::json!({"id":request.id});
        let status = command(&control, "keep_cancel", cancel.clone()).await.unwrap();
        assert_eq!(status["state"], "cancelling");
        assert_eq!(status["protection"], "ram");
        assert_eq!(control.pool.lock().unwrap().get(request.id).unwrap().charge, MAX_TAKE_BYTES);
        unlock_tx.send(()).unwrap();
        blocker.join().unwrap();
        let status = settled_after_prepare(&control, request.id).await;
        assert_eq!(status["state"], "cancelled");
        assert_eq!(status["protection"], "none");
        assert!(status["error"].is_null());
        assert_eq!(control.pool.lock().unwrap().get(request.id).unwrap().charge, 0);
        assert_eq!(command(&control, "keep_cancel", cancel).await.unwrap(), status);
        assert_eq!(command(&control, "keep", keep).await.unwrap(), status);
    }

    #[test]
    fn keep_mime_follows_explicit_source_namespace() {
        assert_eq!(mime_for_source("24:0"), kaijutsu_audio::MIDI_HISTORY_MIME);
        assert_eq!(mime_for_source("pcm:mic"), kaijutsu_audio::PCM_WAV_MIME);
    }

    #[tokio::test]
    async fn inventory_always_reports_pcm_scope_without_opening_inputs() {
        let control = controller();
        let value: serde_json::Value = serde_json::from_slice(
            &control.handle("inventory", b"{}").await.unwrap()
        ).unwrap();
        assert_eq!(value["state"], "disabled");
        assert_eq!(value["transfer"], "pull-v1");
        assert_eq!(value["pcm"]["state"], "disabled");
        assert_eq!(value["pcm"]["mime"], "audio/wav");
        assert_eq!(value["pcm"]["sources"].as_array().unwrap().len(), 0);
        assert_eq!(value["pcm"]["keep_available"], false);
        assert!(value["pcm"]["export_scope"].as_str().unwrap().contains("explicit kj audio keep only"));
    }

    #[tokio::test]
    async fn non_pcm_refusals_on_midi_disabled_controller_do_not_strand_budget() {
        let control = controller();
        for _ in 0..2 {
            let value = serde_json::to_value(request()).unwrap();
            let error = command(&control, "keep", value).await.unwrap_err();
            assert!(error.contains("MIDI is disabled"), "{error}");
        }
        assert!(control.pool.lock().unwrap().takes.is_empty(), "refusals must not retain charged reservations");
        let pcm_request = KeepRequest { source: "pcm:mic".into(), ..request() };
        assert!(control.pool.lock().unwrap().reserve(pcm_request).unwrap());
    }

    #[tokio::test]
    async fn pcm_keep_read_and_retry_are_refused_while_held() {
        let control = controller();
        let request = KeepRequest { source: "pcm:mic".into(), ..request() };
        let error = command(&control, "keep", serde_json::to_value(&request).unwrap()).await.unwrap_err();
        assert!(error.contains("--hold-pcm-keep"), "{error}");
        assert!(control.pool.lock().unwrap().takes.is_empty());

        let bytes = &b"take"[..];
        ready(&control, &request, Arc::from(bytes));
        let retry = serde_json::json!({"id":request.id,"previous_attempt":request.attempt,"attempt":Uuid::new_v4()});
        let error = command(&control, "keep_retry", retry).await.unwrap_err();
        assert!(error.contains("--hold-pcm-keep"), "{error}");
        let read = serde_json::json!({"id":request.id,"attempt":request.attempt,"hash":ContentHash::from_data(bytes),"offset":0,"length":4});
        let error = control.handle("keep_read", &serde_json::to_vec(&read).unwrap()).await.unwrap_err();
        assert!(error.contains("--hold-pcm-keep"), "{error}");
        assert_eq!(control.pool.lock().unwrap().get(request.id).unwrap().status.attempt, request.attempt);
    }

    #[tokio::test]
    async fn pcm_keep_without_a_head_fails_explicitly_without_stranding_budget() {
        let mut control = controller();
        control.pcm_keep_enabled = true;
        let request = KeepRequest { source: "pcm:mic".into(), ..request() };
        let status = command(&control, "keep", serde_json::to_value(&request).unwrap()).await.unwrap();
        assert_eq!(status["state"], "preparing");
        let status = settled_after_prepare(&control, request.id).await;
        assert_eq!(status["state"], "failed");
        assert!(status["error"].as_str().unwrap().contains("read head"));
        assert_eq!(status["protection"], "none");
        assert_eq!(status["bytes"], 0);
        assert!(status["hash"].is_null());
        assert_eq!(control.pool.lock().unwrap().get(request.id).unwrap().charge, 0);
    }

    #[test]
    fn pcm_artifact_is_original_rate_wav_with_manifest_and_no_base64() {
        use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples, PcmTimeMap, PcmWindow};
        let format = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: PcmSampleFormat::F32,
        };
        let window = PcmWindow {
            format,
            start_frame: 96_000,
            end_frame: 96_000 + 480,
            time_map: PcmTimeMap::new(48_000, 96_000, 10_000_000_000).unwrap(),
            samples: PcmSamples::F32((0..960).map(|i| i as f32 / 1000.0).collect()),
        };
        let snapshot = crate::pcm_history::PcmSnapshot {
            window,
            stream_gaps: 0,
            stream_lost_frames: 0,
            stream_lost_frames_estimated: 0,
            stream_loss_unknown: 0,
            drift_ppb: 0,
        };
        let selection = request();
        let pcm_selection = KeepRequest {
            source: "pcm:mic".into(),
            seconds: 1,
            ..selection
        };
        let wav = encode_pcm_artifact(
            &pcm_selection,
            "audio/test",
            "instance-1",
            kaijutsu_audio::ClockSnapshot {
                offset_ns: None,
                uncertainty_ns: None,
                samples: 0,
                dialed_in: false,
                sampled_at_epoch_ns: 0,
            },
            &snapshot,
        ).unwrap();
        let parsed = kaijutsu_audio::parse_pcm_wav(&wav).unwrap();
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.frames, 480);
        assert_eq!(parsed.data.len(), 480 * 8);
        let manifest: serde_json::Value = serde_json::from_slice(&parsed.manifest.unwrap()).unwrap();
        assert_eq!(manifest["v"], 2);
        assert_eq!(manifest["kind"], "pcm-wav");
        assert_eq!(manifest["mime"], "audio/wav");
        assert_eq!(manifest["request_id"], pcm_selection.id.to_string());
        assert_eq!(manifest["source"], "pcm:mic");
        assert_eq!(manifest["format"]["sample_rate"], 48_000);
        assert_eq!(manifest["window_start_frame"], 96_000);
        assert_eq!(manifest["window_end_frame"], 96_480);
        assert_eq!(manifest["window_start_ns"], 10_000_000_000u64);
        assert_eq!(manifest["window_end_ns"], 10_010_000_000u64);
        assert_eq!(manifest["anchor_epoch_ns"], 10_000_000_000u64);
        assert_eq!(manifest["time_map"]["anchor"]["frame"], 96_000);
        assert_eq!(manifest["gaps"].as_array().unwrap().len(), 0);
        assert_eq!(manifest["clock"]["dialed_in"], false);
    }
    #[test]
    fn fake_input_prepare_preserves_exact_stereo_samples_and_offsets() {
        use crate::pcm_history::{PcmHistoryLimits, PcmHistoryStore};
        use crate::pcm_in::{PcmCaptureQueue, QueueDrainer};
        use kaijutsu_audio::{parse_pcm_wav, PcmFormat, PcmSampleFormat, PcmSamples};
        let rate = 48_000u32;
        let format = PcmFormat { sample_rate: rate, channels: 2, sample_format: PcmSampleFormat::F32 };
        let frame_bytes = format.frame_bytes();
        let base = std::time::Instant::now() - std::time::Duration::from_millis(12_500);
        let parts = PcmCaptureQueue::split(format).unwrap();
        let mut producer = parts.producer;
        let mut consumer = parts.consumer;
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 10 * rate as usize * frame_bytes + 4096,
            ..PcmHistoryLimits::default()
        }).unwrap();
        let generation = store.watch_started("pcm:fake", format, base).unwrap();
        let mut drainer = QueueDrainer::new("pcm:fake".into(), format);
        let total_frames = 12u64 * u64::from(rate);
        let block_frames = 960usize;
        let sample_value = |frame: u64, channel: usize| -> f32 {
            let base = ((frame % 1000) as f32 - 500.0) / 1000.0;
            if channel == 0 { base } else { -base - 0.01 }
        };
        let mut frame = 0u64;
        while frame < total_frames {
            let frames = block_frames.min((total_frames - frame) as usize);
            let mut samples = vec![0.0f32; frames * 2];
            for local in 0..frames {
                let absolute = frame + local as u64;
                samples[local * 2] = sample_value(absolute, 0);
                samples[local * 2 + 1] = sample_value(absolute, 1);
            }
            // Distinct impulse markers at alternating channels on half-second beats.
            for beat in 0..24u64 {
                let onset = beat * u64::from(rate) / 2;
                if onset >= frame && onset < frame + frames as u64 {
                    let channel = if beat % 2 == 0 { 0 } else { 1 };
                    samples[((onset - frame) as usize) * 2 + channel] = 0.8;
                }
            }
            let raw: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
            let observed = base + std::time::Duration::from_nanos(
                (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64
            );
            let epoch_ns = 1_700_000_000_000_000_000u64
                + (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64;
            assert!(producer.push_block(frame, observed, epoch_ns, &raw));
            frame += frames as u64;
            if frame.is_multiple_of(4800) {
                drainer.drain(&mut consumer, &mut store, observed);
            }
        }
        drainer.drain(&mut consumer, &mut store, base + std::time::Duration::from_secs(12));
        let head = store.head("pcm:fake").unwrap();
        assert_eq!(head.frame, total_frames);
        let status = store.inventory(head.at).remove(0);
        assert!(status.retained_frames >= 8 * u64::from(rate));
        assert!(status.retained_bytes <= store.limits().source_bytes);

        let selection = KeepRequest {
            id: Uuid::new_v4(),
            source: "pcm:fake".into(),
            generation,
            seconds: 8,
            transfer: KeepTransfer::PullV1,
            attempt: Uuid::new_v4(),
            window: None,
        };
        let store_arc = Arc::new(Mutex::new(store));
        let mut control = controller();
        control.pcm = store_arc;
        control.pcm_keep_enabled = true;
        let wav = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(control.prepare_pcm(&selection))
            .unwrap();
        let parsed = parse_pcm_wav(wav.as_bytes()).unwrap();
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.frames, 8 * u64::from(rate));
        assert_eq!(parsed.data.len(), 8 * rate as usize * frame_bytes);
        let manifest: serde_json::Value =
            serde_json::from_slice(parsed.manifest.as_ref().unwrap()).unwrap();
        let start = head.frame - 8 * u64::from(rate);
        assert_eq!(manifest["window_start_frame"], start);
        assert_eq!(manifest["window_end_frame"], head.frame);
        assert_eq!(manifest["frames"], 8 * u64::from(rate));
        assert_eq!(manifest["anchor_epoch_ns"], manifest["window_start_ns"]);
        let start_ns = manifest["window_start_ns"].as_u64().unwrap();
        let end_ns = manifest["window_end_ns"].as_u64().unwrap();
        assert!(end_ns.saturating_sub(start_ns).abs_diff(8_000_000_000) <= 1);
        // Compare every exported sample byte against the deterministic source
        // sequence for the exact half-open window.
        let mut expected = Vec::with_capacity(parsed.data.len());
        for absolute in start..head.frame {
            expected.extend_from_slice(&sample_value(absolute, 0).to_le_bytes());
            expected.extend_from_slice(&sample_value(absolute, 1).to_le_bytes());
        }
        // Overlay the same impulse markers on the expected byte buffer.
        for beat in 8..24u64 {
            let onset = beat * u64::from(rate) / 2;
            if onset < start || onset >= head.frame {
                continue;
            }
            let relative = (onset - start) as usize;
            let byte = relative * frame_bytes;
            let channel = if beat % 2 == 0 { 0 } else { 1 };
            expected[byte + channel * 4..byte + channel * 4 + 4]
                .copy_from_slice(&0.8f32.to_le_bytes());
        }
        assert_eq!(parsed.data, expected, "full WAV payload must match source samples exactly");
        // Inject loss after the head: a gap inside the 8 s window is refused.
        {
            let mut store = control.pcm.lock().unwrap();
            store.mark_loss("pcm:fake", head.at + std::time::Duration::from_millis(10));
            let gap_start = head.frame + 100;
            let gap_observed = head.at + std::time::Duration::from_millis(100);
            store.ingest_block(
                "pcm:fake",
                gap_start,
                1_700_000_000_000_000_000 + 13_000_000_000,
                gap_observed,
                PcmSamples::F32(vec![0.0; 960 * 2]),
            ).unwrap();
            let gap_head = store.head("pcm:fake").unwrap();
            let error = store.keep("pcm:fake", generation, 8.0, gap_head.at).unwrap_err();
            assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");
        }
    }

    #[tokio::test]
    async fn stale_pcm_head_is_refused_before_snapshotting() {
        use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};
        let format = PcmFormat { sample_rate: 8_000, channels: 1, sample_format: PcmSampleFormat::F32 };
        let now = std::time::Instant::now();
        let store = Arc::new(Mutex::new(crate::pcm_history::PcmHistoryStore::default()));
        let generation = store
            .lock()
            .unwrap()
            .watch_started("pcm:stale", format, now - std::time::Duration::from_secs(5))
            .unwrap();
        store
            .lock()
            .unwrap()
            .ingest_block(
                "pcm:stale",
                0,
                1_000,
                now - std::time::Duration::from_secs(4),
                PcmSamples::F32(vec![0.0; 8_000]),
            )
            .unwrap();
        let mut control = controller();
        control.pcm = store;
        control.pcm_keep_enabled = true;
        let selection = KeepRequest {
            id: Uuid::new_v4(),
            source: "pcm:stale".into(),
            generation,
            seconds: 1,
            transfer: KeepTransfer::PullV1,
            attempt: Uuid::new_v4(),
            window: None,
        };
        let error = control.prepare_pcm(&selection).await.unwrap_err();
        assert!(error.contains("stale"), "{error}");
    }

    #[test]
    fn pcm_window_maps_back_from_the_head_at_the_fitted_rate() {
        use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples, PcmTimeMap, PcmWindow};
        let format = PcmFormat { sample_rate: 48_000, channels: 1, sample_format: PcmSampleFormat::F32 };
        let mut window = PcmWindow {
            format,
            start_frame: 1_000,
            end_frame: 49_000,
            time_map: PcmTimeMap::new(48_000, 1_000, 0).unwrap(),
            samples: PcmSamples::F32(vec![0.0; 48_000]),
        };
        let head_at = std::time::Instant::now();
        let captured_at = head_at + std::time::Duration::from_millis(30);
        // A device 100 ppm fast covers 48 000 frames in 999 900 009 ns.
        remap_window_to_kernel_time(&mut window, 49_000, head_at, captured_at, 50_000_000_000, 100_000);
        assert_eq!(window.end_epoch_ns(), 49_970_000_000);
        assert_eq!(window.start_epoch_ns(), 49_970_000_000 - 999_900_009);
        assert_eq!(window.time_map.drift_ppb, 100_000);
    }

    #[test]
    fn a_past_window_is_labelled_back_from_the_head_not_at_it() {
        use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples, PcmTimeMap, PcmWindow};
        let format = PcmFormat { sample_rate: 48_000, channels: 1, sample_format: PcmSampleFormat::F32 };
        // One second of audio ending 10 s (480 000 frames) before the head.
        let mut window = PcmWindow {
            format, start_frame: 1_000, end_frame: 49_000,
            time_map: PcmTimeMap::new(48_000, 1_000, 0).unwrap(),
            samples: PcmSamples::F32(vec![0.0; 48_000]),
        };
        let head_at = std::time::Instant::now();
        remap_window_to_kernel_time(&mut window, 49_000 + 480_000, head_at, head_at, 50_000_000_000, 0);
        assert_eq!(window.end_epoch_ns(), 40_000_000_000, "ten seconds before the head's kernel time");
        assert_eq!(window.start_epoch_ns(), 39_000_000_000);
    }

    #[tokio::test]
    async fn late_positive_clock_offset_updates_pcm_epoch_mapping_and_uncertainty() {
        use kaijutsu_audio::{parse_pcm_wav, ClockSample, PcmFormat, PcmSampleFormat, PcmSamples};
        let format = PcmFormat { sample_rate: 48_000, channels: 1, sample_format: PcmSampleFormat::F32 };
        let base = std::time::Instant::now();
        let observed = base - std::time::Duration::from_secs(2);
        let started = base - std::time::Duration::from_secs(3);
        let old_epoch_ns = kaijutsu_client::local_epoch_ns().saturating_sub(2_000_000_000);
        let store = Arc::new(Mutex::new(crate::pcm_history::PcmHistoryStore::default()));
        let generation = store
            .lock()
            .unwrap()
            .watch_started("pcm:clock", format, started)
            .unwrap();
        store
            .lock()
            .unwrap()
            .ingest_block(
                "pcm:clock",
                0,
                old_epoch_ns,
                observed,
                PcmSamples::F32(vec![0.1; 96_000]),
            )
            .unwrap();
        let clock = kaijutsu_client::KernelClockHandle::new();
        let sent = std::time::Instant::now();
        let sent_epoch_ns = kaijutsu_client::local_epoch_ns();
        let received = sent + std::time::Duration::from_millis(2);
        let received_epoch_ns = sent_epoch_ns + 2_000_000;
        let kernel_epoch_ns = sent_epoch_ns + 1_000_000 + 5_000_000_000;
        assert!(clock.observe(ClockSample {
            sent,
            sent_epoch_ns,
            kernel_epoch_ns,
            received,
            received_epoch_ns,
        }));
        let snapshot = clock.snapshot();
        assert_eq!(snapshot.offset_ns, Some(5_000_000_000));
        assert!(!snapshot.dialed_in);
        assert!(snapshot.uncertainty_ns.is_some());
        let mut control = controller();
        control.pcm = store;
        control.clock = clock;
        control.pcm_keep_enabled = true;
        let selection = KeepRequest {
            id: Uuid::new_v4(),
            source: "pcm:clock".into(),
            generation,
            seconds: 1,
            transfer: KeepTransfer::PullV1,
            attempt: Uuid::new_v4(),
            window: None,
        };
        let wav = control.prepare_pcm(&selection).await.unwrap();
        let parsed = parse_pcm_wav(wav.as_bytes()).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(parsed.manifest.as_ref().unwrap()).unwrap();
        let start_ns = manifest["window_start_ns"].as_u64().unwrap();
        let end_ns = manifest["window_end_ns"].as_u64().unwrap();
        let expected_start = control.clock.now_ns().saturating_sub(1_000_000_000);
        assert!(
            start_ns.abs_diff(expected_start) < 200_000_000,
            "late +offset should map the window in kernel time: got {start_ns}, expected ~{expected_start}"
        );
        let old_window_start = old_epoch_ns + 1_000_000_000;
        assert!(start_ns.saturating_sub(old_window_start) > 3_500_000_000);
        assert!(end_ns.saturating_sub(start_ns).abs_diff(1_000_000_000) <= 1);
        assert_eq!(manifest["anchor_epoch_ns"], start_ns);
        assert_eq!(manifest["clock"]["offset_ns"], 5_000_000_000i64);
        assert_eq!(manifest["clock"]["dialed_in"], false);
        assert!(manifest["clock"]["uncertainty_ns"].as_u64().is_some());
    }
    #[test]
    fn kernel_epoch_uses_the_same_clock_snapshot_offset() {
        let snapshot = kaijutsu_audio::ClockSnapshot {
            offset_ns: Some(5_000_000_000),
            uncertainty_ns: Some(1_000_000),
            samples: 3,
            dialed_in: false,
            sampled_at_epoch_ns: 1,
        };
        assert_eq!(kernel_now_from_snapshot(1_700_000_000_000_000_000, &snapshot), 1_700_000_005_000_000_000);
        let identity = kaijutsu_audio::ClockSnapshot { offset_ns: None, ..snapshot };
        assert_eq!(kernel_now_from_snapshot(1_700_000_000_000_000_000, &identity), 1_700_000_000_000_000_000);
    }

    #[tokio::test]
    async fn future_pcm_head_is_refused_before_snapshot() {
        use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};
        let format = PcmFormat { sample_rate: 8_000, channels: 1, sample_format: PcmSampleFormat::F32 };
        let now = std::time::Instant::now();
        let store = Arc::new(Mutex::new(crate::pcm_history::PcmHistoryStore::default()));
        let generation = store
            .lock()
            .unwrap()
            .watch_started("pcm:future", format, now - std::time::Duration::from_secs(1))
            .unwrap();
        store
            .lock()
            .unwrap()
            .ingest_block(
                "pcm:future",
                0,
                1_000,
                now + std::time::Duration::from_millis(40),
                PcmSamples::F32(vec![0.0; 1_600]),
            )
            .unwrap();
        let mut control = controller();
        control.pcm = store;
        control.pcm_keep_enabled = true;
        let selection = KeepRequest {
            id: Uuid::new_v4(),
            source: "pcm:future".into(),
            generation,
            seconds: 1,
            transfer: KeepTransfer::PullV1,
            attempt: Uuid::new_v4(),
            window: None,
        };
        let error = control.prepare_pcm(&selection).await.unwrap_err();
        assert!(error.contains("future"), "{error}");
    }


    /// A node holding MIDI source `24:0` with one event per second, the first
    /// `ago` seconds back, and a fresh read head.
    fn midi_controller(events: usize, ago: u64, spacing_ms: u64) -> (CaptureControl, u64) {
        midi_controller_with(events, ago, spacing_ms, |i| vec![0x90, 60 + (i % 60) as u8, 100])
    }

    fn midi_controller_with(events: usize, ago: u64, spacing_ms: u64, message: impl Fn(usize) -> Vec<u8>) -> (CaptureControl, u64) {
        use kaijutsu_audio::CaptureEvent;
        let mut control = controller();
        let base = std::time::Instant::now() - std::time::Duration::from_secs(ago + 1);
        let mut observation = crate::observer::Observation::new();
        let port = crate::midi_in::ObservedPort {
            facts: crate::midi_match::PortFacts { client_name: "KeyStep Pro".into(), port_name: "MIDI".into(), address: "24:0".into(), usb_id: None },
            readable: true, writable: false, listening: true, error: None,
        };
        observation.history.reconcile(&[port], base).unwrap();
        for i in 0..events {
            let at = base + std::time::Duration::from_millis(1000 + i as u64 * spacing_ms);
            observation.history.ingest(CaptureEvent { epoch_ns: 0, source: "24:0".into(), bytes: message(i) }, at).unwrap();
        }
        observation.head = Some((std::time::Instant::now(), 0));
        control.observation = Some(Arc::new(Mutex::new(observation)));
        (control, kaijutsu_client::local_epoch_ns())
    }

    fn window_params(source: &str, start_ns: u64, end_ns: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"source": source, "start_ns": start_ns, "end_ns": end_ns})).unwrap()
    }

    #[tokio::test]
    async fn midi_window_returns_exactly_the_events_inside_it_on_the_kernel_clock() {
        // Events at 8, 7, 6, 5, 4 and 3 s ago (spacing 1 s, oldest first).
        let (control, now_ns) = midi_controller(6, 8, 1000);
        let s = 1_000_000_000u64;
        // [6.5 s ago, 3.5 s ago) holds the events 6, 5 and 4 s ago.
        let (start, end) = (now_ns - 6 * s - s / 2, now_ns - 3 * s - s / 2);
        let reply: serde_json::Value = serde_json::from_slice(&control.handle("midi_window", &window_params("24:0", start, end)).await.unwrap()).unwrap();
        let events = reply["events"].as_array().unwrap();
        let notes: Vec<u64> = events.iter().map(|e| e["bytes"][1].as_u64().unwrap()).collect();
        assert_eq!(notes, [62, 63, 64], "{reply}");
        assert_eq!(reply["lost"], 0);
        assert_eq!((reply["start_ns"].as_u64().unwrap(), reply["end_ns"].as_u64().unwrap()), (start, end));
        assert!(reply["generation"].as_str().is_some());
        // Times are on the kernel clock: 6, 5, 4 s before now, within scheduling slack.
        for (event, ago) in events.iter().zip([6u64, 5, 4]) {
            let want = now_ns - ago * s;
            let got = event["epoch_ns"].as_u64().unwrap();
            assert!(got.abs_diff(want) < s / 5, "event {ago} s ago landed {} ms off", got.abs_diff(want) / 1_000_000);
        }
        // Read-only: no take reserved.
        assert!(control.pool.lock().unwrap().takes.is_empty());
    }

    #[tokio::test]
    async fn midi_window_kinds_filter_a_dense_clock_stream_before_the_cap() {
        // A clock leader sends 0xF8 every 10 ms; a note-on rides every 50th slot.
        // Unfiltered, 4100 events trip the cap; asked for notes and controllers
        // only, the reply holds just those.
        let message = |i: usize| if i.is_multiple_of(50) { vec![0x90, 60, 100] } else { vec![0xF8] };
        let (control, now_ns) = midi_controller_with(MIDI_WINDOW_MAX_EVENTS + 4, 43, 10, message);
        let s = 1_000_000_000u64;
        let (start, end) = (now_ns - 44 * s, now_ns);
        let error = control.handle("midi_window", &window_params("24:0", start, end)).await.unwrap_err();
        assert!(error.contains("capped at 4096 events"), "{error}");
        let params = serde_json::to_vec(&serde_json::json!({"source": "24:0", "start_ns": start, "end_ns": end, "kinds": [8, 9, 11]})).unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&control.handle("midi_window", &params).await.unwrap()).unwrap();
        let events = reply["events"].as_array().unwrap();
        assert!(!events.is_empty() && events.len() <= 82, "{} events", events.len());
        assert!(events.iter().all(|e| e["bytes"][0] == 0x90), "only the note-ons remain: {reply}");
        // A system or realtime nibble is never a kind.
        for bad in [serde_json::json!([15]), serde_json::json!([7]), serde_json::json!([])] {
            let params = serde_json::to_vec(&serde_json::json!({"source": "24:0", "start_ns": start, "end_ns": end, "kinds": bad})).unwrap();
            let error = control.handle("midi_window", &params).await.unwrap_err();
            assert!(error.contains("kinds"), "{bad}: {error}");
        }
    }

    #[tokio::test]
    async fn midi_window_refuses_an_unknown_source_a_bad_window_and_a_reply_past_the_cap() {
        let (control, now_ns) = midi_controller(3, 4, 1000);
        let s = 1_000_000_000u64;
        let error = control.handle("midi_window", &window_params("99:9", now_ns - 3 * s, now_ns - s)).await.unwrap_err();
        assert!(error.contains("unknown MIDI source '99:9'") && error.contains("24:0"), "{error}");
        let error = control.handle("midi_window", &window_params("24:0", now_ns, now_ns)).await.unwrap_err();
        assert!(error.contains("must end after"), "{error}");
        let error = control.handle("midi_window", &window_params("24:0", now_ns - 121 * s, now_ns)).await.unwrap_err();
        assert!(error.contains("120 s"), "{error}");
        let error = control.handle("midi_window", br#"{"source":"24:0","start_ns":1,"end_ns":2,"extra":1}"#).await.unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        // 4100 events 10 ms apart fit the 120 s window but not the reply.
        let (flooded, now_ns) = midi_controller(MIDI_WINDOW_MAX_EVENTS + 4, 43, 10);
        let error = flooded.handle("midi_window", &window_params("24:0", now_ns - 44 * s, now_ns)).await.unwrap_err();
        assert!(error.contains("capped at 4096 events"), "{error}");
        let ok = flooded.handle("midi_window", &window_params("24:0", now_ns - 44 * s, now_ns - 3 * s)).await.unwrap();
        let ok: serde_json::Value = serde_json::from_slice(&ok).unwrap();
        assert!(ok["events"].as_array().unwrap().len() <= MIDI_WINDOW_MAX_EVENTS);
    }
}
