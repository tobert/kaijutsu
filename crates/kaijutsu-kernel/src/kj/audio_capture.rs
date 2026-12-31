//! Bounded retained-take publication jobs. Hardware remains owned by peers.

use std::collections::BTreeMap;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;
use kaijutsu_types::PrincipalId;
use crate::{Kernel, audio_nodes::{AUDIO_ACTIONS, AudioNodeInfo, AudioRequest}};
use super::{KjCaller, KjDispatcher, KjResult};

/// Active and remembered keep jobs. A snapshot of 5 min of one 48 kHz
/// stereo input is about 8 PCM parts plus one per MIDI source.
const MAX_ACTIVE: usize = 48;
const MAX_JOBS: usize = 128;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const CHUNK_BYTES: u64 = 256 * 1024;
const PULL_V1: &str = "pull-v1";
const CHUNK_WAIT: Duration = Duration::from_secs(5);
const TRANSFER_WAIT: Duration = Duration::from_secs(60);
// Bound full-artifact buffers, including those held by blocking CAS workers.
static TRANSFERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_CANCEL_POLLS: usize = 20;
const ALLOWED_MIMES: [&str; 2] = [
    kaijutsu_audio::MIDI_HISTORY_MIME,
    kaijutsu_audio::PCM_WAV_MIME,
];

#[derive(Default)]
pub(super) struct KeepJobs(Mutex<BTreeMap<Uuid, Arc<Job>>>);

#[derive(Default)]
struct CancelPollerState {
    active: bool,
    pending: bool,
}

struct Job {
    id: Uuid,
    node: String,
    instance: String,
    principal: PrincipalId,
    /// The actor and requester of the `kj audio keep` that started the job,
    /// frozen then. Only a caller whose actor is one of them reads or
    /// controls it; an empty set answers nobody.
    owners: Vec<PrincipalId>,
    cancel_requested: AtomicBool,
    worker_wake: tokio::sync::Notify,
    state: Mutex<State>,
    operation: tokio::sync::Mutex<()>,
    cancel_poller: Mutex<CancelPollerState>,
}

struct State {
    phase: &'static str,
    bytes: u64,
    hash: Option<String>,
    error: Option<String>,
    mime: Option<&'static str>,
    protocol_error: bool,
    attempt: Uuid,
    retry: Option<Uuid>,
    preflight: Option<Preflight>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Preflight {
    bytes: u64,
    hash: String,
}

fn terminal(phase: &str) -> bool { matches!(phase, "complete" | "cancelled") }

impl State {
    fn prepare_failed(&self) -> bool { self.phase == "failed" && self.preflight.is_none() }

    fn settled(&self) -> bool { terminal(self.phase) || self.prepare_failed() }
}

impl Job {
    fn view(&self) -> Value {
        let state = self.state.lock();
        json!({"id": self.id, "node": self.node, "instance": self.instance,
            "state": state.phase, "bytes": state.bytes, "hash": state.hash, "mime": state.mime,
            "error": state.error, "protection": if state.hash.is_some() { "kernel-cas" }
                else if state.phase == "cancelled" || state.prepare_failed() { "none" }
                else if matches!(state.phase, "reserving" | "cancelling") { "unconfirmed" }
                else { "daemon-ram" }})
    }

    fn worker_phase(&self) -> Option<&'static str> {
        let state = self.state.lock();
        (!state.settled() && !state.protocol_error && !self.cancel_requested.load(Ordering::Acquire)).then_some(state.phase)
    }

    fn error(&self, error: String) { self.state.lock().error = Some(error); }

    fn protocol_error(&self, error: String) {
        let mut state = self.state.lock();
        state.error = Some(error);
        state.protocol_error = true;
    }
}

impl KeepJobs {
    fn insert(&self, job: Arc<Job>) -> Result<(), String> {
        let mut jobs = self.0.lock();
        if jobs.values().filter(|j| !j.state.lock().settled()).count() >= MAX_ACTIVE {
            return Err(format!("audio keep has {MAX_ACTIVE} active jobs; finish or cancel one first"));
        }
        if jobs.len() >= MAX_JOBS {
            let old = jobs.iter().find(|(_, j)| j.state.lock().settled()).map(|(id, _)| *id)
                .ok_or_else(|| "audio keep job limit reached".to_string())?;
            jobs.remove(&old);
        }
        jobs.insert(job.id, job);
        Ok(())
    }

    /// The job `id` if `actor` owns it. Another caller's job reads as unknown,
    /// so a refusal says nothing about whether it exists.
    fn get(&self, id: Uuid, actor: PrincipalId) -> Result<Arc<Job>, String> {
        self.0.lock().get(&id).filter(|job| job.owners.contains(&actor)).cloned()
            .ok_or_else(|| format!("unknown audio keep {id}; jobs are ephemeral"))
    }
}

fn select_node(kernel: &Kernel, node: &str) -> Result<AudioNodeInfo, String> {
    let mut nodes = kernel.audio_nodes().read().instances_of(node);
    if nodes.len() == 1 { return Ok(nodes.remove(0)); }
    Err(format!("'{node}' has {} connected instances; exactly one is required", nodes.len()))
}

async fn select_instance(kernel: &Kernel, node: &str) -> Result<String, String> {
    Ok(select_node(kernel, node)?.instance)
}

fn attached(kernel: &Kernel, node: &str, instance: &str) -> Result<AudioNodeInfo, String> {
    kernel.audio_nodes().read().attachment_for(node, instance).map(|(info, _)| info.clone())
        .ok_or_else(|| format!("audio instance '{instance}' of '{node}' is disconnected; protected material has not been released"))
}

fn job_attachment(kernel: &Kernel, job: &Job) -> Result<AudioNodeInfo, String> {
    let info = attached(kernel, &job.node, &job.instance)?;
    if info.principal != job.principal { return Err("audio keep belongs to another principal".into()); }
    Ok(info)
}

fn check_current(registry: &crate::audio_nodes::AudioNodeRegistry, expected: &AudioNodeInfo) -> Result<(), String> {
    match registry.attachment_for(&expected.node, &expected.instance) {
        Some((info, _)) if info.attach_id == expected.attach_id && info.principal == expected.principal => Ok(()),
        _ => Err("audio attachment changed while the request was in flight".into()),
    }
}

fn check_live(kernel: &Kernel, info: &AudioNodeInfo) -> Result<(), String> {
    match kernel.kernel_db().lock().get_character(info.principal) {
        Ok(Some(row)) if row.retired_at.is_none() && row.name == info.node => Ok(()),
        _ => Err(format!("audio instance '{}' is not held by the live character '{}'", info.instance, info.node)),
    }
}

async fn invoke(kernel: &Kernel, node: &str, instance: &str, action: &str, params: Value) -> Result<Value, String> {
    invoke_within(kernel, node, instance, action, params, kaijutsu_types::timeout::audio_node::KERNEL_WAIT, "audio peer timed out; acknowledgement may be pending").await
}

async fn invoke_within(kernel: &Kernel, node: &str, instance: &str, action: &str, params: Value, wait: Duration, timed_out: &str) -> Result<Value, String> {
    if !AUDIO_ACTIONS.contains(&action) { return Err(format!("'{action}' is not an audio node action")); }
    let info = attached(kernel, node, instance)?;
    let bytes = invoke_bytes(kernel, &info, action, params, wait, timed_out).await?;
    parse_reply(&bytes)
}

async fn invoke_json(kernel: &Kernel, info: &AudioNodeInfo, action: &str, params: Value) -> Result<Value, String> {
    let bytes = invoke_bytes(kernel, info, action, params, kaijutsu_types::timeout::audio_node::KERNEL_WAIT,
        "audio peer timed out; acknowledgement may be pending").await?;
    parse_reply(&bytes)
}

fn parse_reply(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("invalid audio peer reply: {e}"))
}

async fn invoke_bytes(kernel: &Kernel, info: &AudioNodeInfo, action: &str, params: Value, wait: Duration, timed_out: &str) -> Result<Vec<u8>, String> {
    if !AUDIO_ACTIONS.contains(&action) { return Err(format!("'{action}' is not an audio node action")); }
    let sender = {
        let registry = kernel.audio_nodes().read();
        check_current(&registry, info)?;
        registry.attachment_for(&info.node, &info.instance).expect("checked attachment").1.clone()
    };
    check_live(kernel, info)?;
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let request = AudioRequest { action: action.into(), params: serde_json::to_vec(&params).map_err(|e| e.to_string())?, reply };
    let response = tokio::time::timeout(wait, async {
        // Queuing may wait. Recheck after obtaining a slot before sending.
        let permit = sender.reserve().await.map_err(|_| "audio peer disconnected".to_string())?;
        check_live(kernel, info)?;
        {
            let registry = kernel.audio_nodes().read();
            check_current(&registry, info)?;
            permit.send(request);
        }
        receiver.await.map_err(|_| "audio peer dropped reply".to_string())
    }).await.map_err(|_| timed_out.to_string())??;
    check_current(&kernel.audio_nodes().read(), info)?;
    check_live(kernel, info)?;
    let bytes = response?;
    if action == "keep_read" && bytes.len() > CHUNK_BYTES as usize { return Err("oversized audio keep chunk".into()); }
    Ok(bytes)
}


/// The server-owned MIME for a keep source: `pcm:` sources publish WAV,
/// everything else MIDI history. Fixed when the job is created; the peer's
/// reply never chooses it.
fn mime_for_source(source: &str) -> &'static str {
    if source.starts_with("pcm:") { kaijutsu_audio::PCM_WAV_MIME } else { kaijutsu_audio::MIDI_HISTORY_MIME }
}

/// The expected MIME comes from the server-owned job state, never from the
/// peer reply.
fn expected_mime(job: &Job) -> Result<&'static str, String> {
    match job.state.lock().mime {
        Some(mime) if ALLOWED_MIMES.contains(&mime) => Ok(mime),
        _ => Err("audio keep has no server-owned MIME type".into()),
    }
}

/// Every keep reply declares its MIME type, and it must match the
/// server-owned expected MIME. Missing or malformed fields are refused.
fn validate_mime(value: &Value, expected: &str) -> Result<(), String> {
    match value.get("mime") {
        None => Err(format!("audio keep reply omits its MIME type; expected '{expected}'")),
        Some(Value::String(mime)) if mime == expected => Ok(()),
        Some(Value::String(mime)) => Err(format!(
            "audio keep MIME '{mime}' does not match expected '{expected}'"
        )),
        Some(_) => Err("audio keep reply has a malformed MIME type".into()),
    }
}

fn validate_reply(value: &Value, id: Uuid, expected_mime: &str) -> Result<u64, String> {
    if value.get("id").and_then(Value::as_str) != Some(id.to_string().as_str()) {
        return Err("audio peer replied with a different keep id".into());
    }
    let bytes = value.get("bytes").and_then(Value::as_u64).ok_or("audio keep reply has no byte count")?;
    if bytes > MAX_BYTES { return Err(format!("audio keep exceeds {MAX_BYTES} encoded bytes")); }
    validate_mime(value, expected_mime)?;
    Ok(bytes)
}

fn pull_version(info: &AudioNodeInfo, inventory: &Value) -> Result<(), String> {
    if inventory["transfer"] != PULL_V1 {
        return Err(format!("audio node '{}' does not support pull-v1; upgrade kaijutsu-audiod", info.node));
    }
    Ok(())
}

fn reply_envelope(job: &Job, value: &Value) -> Result<(), String> {
    if value["transfer"] != PULL_V1 || value.get("upload_path").is_some() {
        return Err("audio keep reply is not a pull-v1 response".into());
    }
    if value["id"].as_str() != Some(job.id.to_string().as_str()) {
        return Err("audio peer replied with a different keep id".into());
    }
    Ok(())
}

fn known_reply(job: &Job, value: &Value) -> Result<(Uuid, u64), String> {
    reply_envelope(job, value)?;
    let bytes = validate_reply(value, job.id, expected_mime(job)?)?;
    let attempt = value["attempt"].as_str().and_then(|s| Uuid::parse_str(s).ok()).ok_or("audio keep has no valid attempt")?;
    Ok((attempt, bytes))
}

fn preflight(value: &Value, bytes: u64) -> Result<Preflight, String> {
    if bytes == 0 || bytes > MAX_BYTES { return Err("audio keep has an invalid artifact length".into()); }
    let hash = value["hash"].as_str().ok_or("audio keep has no preflight hash")?;
    let canonical = kaijutsu_cas::ContentHash::from_str_checked(hash).map_err(|e| e.to_string())?;
    if canonical.as_str() != hash { return Err("audio keep preflight hash is not canonical".into()); }
    Ok(Preflight { bytes, hash: canonical.to_string() })
}

fn result(value: Value) -> KjResult { KjResult::ok_with_data(value.to_string(), value) }

fn owners_of(caller: &KjCaller) -> Vec<PrincipalId> {
    let mut owners = vec![caller.inv.actor_id];
    if caller.inv.principal_id != caller.inv.actor_id { owners.push(caller.inv.principal_id); }
    owners
}

/// `[start, end)` on the kernel clock, in epoch nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeepWindow {
    pub start_epoch_ns: u64,
    pub end_epoch_ns: u64,
}

pub(super) struct SnapshotRequest {
    pub nodes: Vec<String>,
    pub sources: Vec<String>,
    pub last: Duration,
    pub ago: Duration,
    pub into: Option<String>,
    pub all: bool,
}

/// The longest window one snapshot takes (the most any retention allows).
const SNAPSHOT_MAX: Duration = Duration::from_secs(60 * 60);
/// The most parts one snapshot asks for at once, within the daemon's RAM
/// take pool (32 whole artifacts) and the kernel's active keep jobs.
const SNAPSHOT_MAX_PARTS: usize = 32;
/// How long a snapshot waits for its pulls before reporting them pending.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(120);
pub(crate) const SNAPSHOT_MIME: &str = "application/vnd.kaijutsu.audio-snapshot+json";
/// Kept off each PCM part, below the node's per-artifact maximum, so a
/// window that rounds up a frame still fits.
const PART_MARGIN: Duration = Duration::from_secs(1);
/// Kept off the oldest retained edge, which moves on while the keeps travel.
const EDGE_MARGIN: Duration = Duration::from_millis(500);

fn epoch_now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// One source a snapshot can take, read from a node's inventory.
#[derive(Clone, Debug, PartialEq)]
struct SnapshotCandidate {
    source: String,
    /// A human name: the MIDI port's client, or the PCM address.
    label: String,
    generation: Uuid,
    covered_seconds: f64,
    /// PCM: the longest window one artifact holds. MIDI: none.
    max_part_seconds: Option<u32>,
}

/// The listening sources of a node that hold anything: MIDI sources with
/// retained events, and PCM inputs with coverage.
fn snapshot_candidates(inventory: &Value) -> Vec<SnapshotCandidate> {
    let mut out = Vec::new();
    let ports = inventory["ports"].as_array().cloned().unwrap_or_default();
    for source in inventory["sources"].as_array().into_iter().flatten() {
        let (Some(address), Some(generation)) = (source["address"].as_str(), source["generation"].as_str().and_then(|g| g.parse().ok())) else { continue };
        if source["listening"] != true || source["retained_events"].as_u64().unwrap_or(0) == 0 { continue; }
        let label = ports.iter().find(|p| p["address"] == address)
            .and_then(|p| p["client_name"].as_str()).unwrap_or(address).to_string();
        out.push(SnapshotCandidate { source: address.into(), label, generation,
            covered_seconds: source["covered_seconds"].as_f64().unwrap_or(0.0), max_part_seconds: None });
    }
    for source in inventory["pcm"]["sources"].as_array().into_iter().flatten() {
        let (Some(address), Some(generation)) = (source["address"].as_str(), source["generation"].as_str().and_then(|g| g.parse().ok())) else { continue };
        if source["listening"] != true || source["covered_seconds"].as_f64().unwrap_or(0.0) <= 0.0 { continue; }
        out.push(SnapshotCandidate { source: address.into(), label: address.into(), generation,
            covered_seconds: source["covered_seconds"].as_f64().unwrap_or(0.0),
            max_part_seconds: source["max_keep_seconds"].as_u64().map(|s| s as u32) });
    }
    out
}

/// The windows to keep from `candidate`: `[start, end)` trimmed to what it
/// still holds, and for PCM split into consecutive parts one artifact holds.
fn plan_parts(candidate: &SnapshotCandidate, start_ns: u64, end_ns: u64, now_ns: u64) -> Result<Vec<KeepWindow>, String> {
    let covered_from = now_ns.saturating_sub((candidate.covered_seconds * 1e9) as u64) + EDGE_MARGIN.as_nanos() as u64;
    let start = start_ns.max(covered_from);
    if start >= end_ns {
        return Err(format!("holds only the last {:.1} s", candidate.covered_seconds));
    }
    let Some(max_part) = candidate.max_part_seconds else {
        return Ok(vec![KeepWindow { start_epoch_ns: start, end_epoch_ns: end_ns }]);
    };
    let part = Duration::from_secs(u64::from(max_part)).saturating_sub(PART_MARGIN);
    if part.is_zero() {
        return Err(format!("its format allows only {max_part} s per artifact"));
    }
    let step = part.as_nanos() as u64;
    let mut parts = Vec::new();
    let mut at = start;
    while at < end_ns {
        let next = (at + step).min(end_ns);
        parts.push(KeepWindow { start_epoch_ns: at, end_epoch_ns: next });
        at = next;
    }
    Ok(parts)
}

/// The pointer block's text: when, how long, and every part's hash, so a
/// person or model can find and fetch the take.
fn snapshot_summary(manifest: &Value, manifest_hash: &str) -> String {
    let start = manifest["kept_start_epoch_ns"].as_u64().or(manifest["start_epoch_ns"].as_u64()).unwrap_or(0);
    let end = manifest["kept_end_epoch_ns"].as_u64().or(manifest["end_epoch_ns"].as_u64()).unwrap_or(0);
    let requested = manifest["requested_at_epoch_ns"].as_u64().unwrap_or(0);
    let mut text = format!(
        "audio snapshot: {:.1} s, ending {:.1} s before the request\nmanifest {manifest_hash} ({SNAPSHOT_MIME})\n",
        (end.saturating_sub(start)) as f64 / 1e9,
        (requested.saturating_sub(end)) as f64 / 1e9,
    );
    for part in manifest["parts"].as_array().into_iter().flatten() {
        let seconds = (part["end_epoch_ns"].as_u64().unwrap_or(0).saturating_sub(part["start_epoch_ns"].as_u64().unwrap_or(0))) as f64 / 1e9;
        text.push_str(&format!("- {} {} ({}), {seconds:.1} s, {}: {}\n",
            part["node"].as_str().unwrap_or("?"), part["source"].as_str().unwrap_or("?"),
            part["label"].as_str().unwrap_or("?"), part["mime"].as_str().unwrap_or("?"), part["hash"].as_str().unwrap_or("?")));
    }
    for part in manifest["pending"].as_array().into_iter().flatten() {
        text.push_str(&format!("- pending {} {} ({}): kj audio keep-status {}\n",
            part["node"].as_str().unwrap_or("?"), part["source"].as_str().unwrap_or("?"),
            part["state"].as_str().unwrap_or("?"), part["job"].as_str().unwrap_or("?")));
    }
    for skipped in manifest["skipped"].as_array().into_iter().flatten() {
        text.push_str(&format!("- skipped {} {}: {}\n", skipped["node"].as_str().unwrap_or("?"),
            skipped["source"].as_str().unwrap_or(""), skipped["reason"].as_str().unwrap_or("?")));
    }
    text
}

/// What `kj audio notes` asks of the node and the transport.
pub(super) struct NotesRequest {
    pub node: String,
    pub source: String,
    pub track: String,
    pub beats: u32,
    pub bar_beats: u32,
    /// Beats fetched before the window, so the transcriber can recover notes
    /// held into it. Default: two bars.
    pub lookback_beats: Option<u32>,
    pub end_beat: Option<i64>,
}

/// The whole of `kj audio notes` waits this long on the node and the beat
/// scheduler together, so a phrase's tick never stalls on a cold node.
const NOTES_WAIT: Duration = Duration::from_secs(1);
/// Grid steps per beat handed to the transcriber (sixteenth notes in 4/4).
const NOTES_GRID: u32 = 4;

/// A track's beat grid: `playhead` fell at `anchor_ns` on the kernel clock and
/// beats are `period_ns` apart. The transport keeps this anchor current under
/// either clock; under `modeled` its period and phase follow the external
/// clock, so a played event maps onto the beat the band heard it on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BeatGrid {
    pub playhead: i64,
    pub anchor_ns: u64,
    pub period_ns: u64,
}

impl BeatGrid {
    pub fn beat_at(&self, epoch_ns: u64) -> f64 {
        self.playhead as f64 + (epoch_ns as i128 - self.anchor_ns as i128) as f64 / self.period_ns as f64
    }
    pub fn ns_at(&self, beat: f64) -> u64 {
        (self.anchor_ns as i128 + ((beat - self.playhead as f64) * self.period_ns as f64).round() as i128).max(0) as u64
    }
}

/// The window `kj audio notes` reads, as (start beat, end beat, beats): exactly
/// `[end - beats, end)`. An explicit `end_beat` is taken as given, and refused
/// when it is later than the beat `now_ns` falls on. Without one the window
/// ends at the last whole bar line at or before now, so it holds finished bars
/// and never the future.
pub(super) fn notes_window(grid: &BeatGrid, now_ns: u64, beats: u32, bar_beats: u32, end_beat: Option<i64>) -> Result<(i64, i64, u32), String> {
    let now_beat = grid.beat_at(now_ns);
    let end = match end_beat {
        Some(end) if end as f64 > now_beat => {
            return Err(format!("--end-beat {end} is in the future: this track is at beat {now_beat:.1}"));
        }
        Some(end) => end,
        None => {
            let bar = i64::from(bar_beats.max(1));
            (now_beat / bar as f64).floor() as i64 * bar
        }
    };
    Ok((end - i64::from(beats), end, beats))
}

/// `covered_seconds` the inventory reports for MIDI source `address`.
fn covered_seconds(inventory: &Value, address: &str) -> f64 {
    inventory["sources"].as_array().into_iter().flatten()
        .find(|s| s["address"] == address)
        .and_then(|s| s["covered_seconds"].as_f64()).unwrap_or(0.0)
}

/// The listening MIDI source `wanted` names in a node's inventory: its address,
/// or a case-insensitive part of its port's client or port name.
fn match_midi_source(inventory: &Value, wanted: &str) -> Result<String, String> {
    let ports = inventory["ports"].as_array().cloned().unwrap_or_default();
    let known: Vec<(String, String)> = inventory["sources"].as_array().into_iter().flatten()
        .filter(|s| s["listening"] == true)
        .filter_map(|s| s["address"].as_str())
        .map(|address| {
            let port = ports.iter().find(|p| p["address"] == address);
            let name = ["client_name", "port_name"].iter().filter_map(|k| port.and_then(|p| p[*k].as_str())).collect::<Vec<_>>().join(" ");
            (address.to_string(), name)
        }).collect();
    if let Some((address, _)) = known.iter().find(|(a, _)| a == wanted) { return Ok(address.clone()); }
    let needle = wanted.to_lowercase();
    let hits: Vec<_> = known.iter().filter(|(_, name)| !needle.is_empty() && name.to_lowercase().contains(&needle)).collect();
    match hits.as_slice() {
        [(address, _)] => Ok(address.clone()),
        [] => Err(format!("no listening MIDI source matches '{wanted}'; available: {}",
            if known.is_empty() { "none".to_string() } else { known.iter().map(|(a, n)| format!("{a} ({n})")).collect::<Vec<_>>().join(", ") })),
        many => Err(format!("'{wanted}' matches {} MIDI ports: {}; name one by address (--source <address>)", many.len(),
            many.iter().map(|(a, n)| format!("{a} ({n})")).collect::<Vec<_>>().join(", "))),
    }
}

impl KjDispatcher {
    pub(super) async fn audio_devices(&self, node: String) -> KjResult {
        let queried = async {
            let instance = select_instance(self.kernel(), &node).await?;
            invoke(self.kernel(), &node, &instance, "inventory", json!({})).await
        }.await;
        match queried { Ok(value) => result(value), Err(e) => KjResult::Err(e) }
    }

    /// `kj audio notes`: the human's recent MIDI as text. Read-only: nothing
    /// is kept, reserved or written to CAS.
    pub(super) async fn audio_notes(&self, request: NotesRequest) -> KjResult {
        match tokio::time::timeout(NOTES_WAIT, self.notes_inner(&request)).await {
            Ok(Ok(value)) => {
                let mut text = format!("{}\n{}", value["abc"].as_str().unwrap_or_default().trim_end(), value["feel"].as_str().unwrap_or_default());
                if value["partial"] == true {
                    text.push_str(&format!("\n(partial: the node's MIDI history for this source starts at beat {:.1}; earlier playing is missing)",
                        value["covered_start_beat"].as_f64().unwrap_or(0.0)));
                }
                KjResult::ok_with_data(text, value)
            }
            Ok(Err(e)) => KjResult::Err(format!("kj audio notes: {e}")),
            Err(_) => KjResult::Err(format!("kj audio notes: no answer from '{}' or the beat scheduler within {} ms", request.node, NOTES_WAIT.as_millis())),
        }
    }

    async fn notes_inner(&self, request: &NotesRequest) -> Result<Value, String> {
        let kernel = self.kernel();
        let reply = kernel.request_track_snapshot().map_err(|e| match e {
            crate::hyoushigi::BeatSendError::NotWired => {
                format!("no beat scheduler is running, so track '{}' has no live state", request.track)
            }
            crate::hyoushigi::BeatSendError::Full => {
                format!("beat scheduler ingress queue is full, so track '{}' live state is unavailable", request.track)
            }
            crate::hyoushigi::BeatSendError::Closed => {
                format!("beat scheduler is closed, so track '{}' live state is unavailable", request.track)
            }
        })?;
        let snapshots = reply.await.map_err(|_| "the beat scheduler dropped the snapshot request without a reply".to_string())?;
        let Some(track) = snapshots.iter().find(|t| t.id.as_str() == request.track) else {
            let live: Vec<&str> = snapshots.iter().map(|t| t.id.as_str()).collect();
            return Err(format!("unknown track '{}' (live tracks: {})", request.track, if live.is_empty() { "none".into() } else { live.join(", ") }));
        };
        if !track.playing || track.last_epoch_ns == 0 || track.period.is_zero() {
            return Err(format!("track '{}' is not playing, so its beats do not map onto the clock", request.track));
        }
        let grid = BeatGrid { playhead: track.playhead, anchor_ns: track.last_epoch_ns, period_ns: track.period.as_nanos() as u64 };
        let clock = track.clock_kind.clone();
        let instance = select_instance(kernel, &request.node).await?;
        let inventory = invoke_within(kernel, &request.node, &instance, "inventory", json!({}), NOTES_WAIT, "audio node did not answer its inventory").await?;
        let source = match_midi_source(&inventory, &request.source)?;
        let now_ns = epoch_now_ns();
        let (start_beat, end_beat, width) = notes_window(&grid, now_ns, request.beats, request.bar_beats, request.end_beat)?;
        let (start_ns, end_ns) = (grid.ns_at(start_beat as f64), grid.ns_at(end_beat as f64));
        // Coverage resets when the daemon starts, a port is replugged or input is
        // lost, and the node refuses a read that starts before it. Clamp to what
        // the inventory says it holds (less the edge margin, as a snapshot does)
        // and mark the result partial rather than fail.
        let covered_from = now_ns.saturating_sub((covered_seconds(&inventory, &source) * 1e9) as u64) + EDGE_MARGIN.as_nanos() as u64;
        if end_ns <= covered_from {
            return Err(format!("the node holds MIDI from '{source}' only for the last {:.1} s, which starts after this window ends (beat {end_beat})",
                covered_seconds(&inventory, &source)));
        }
        let partial = start_ns < covered_from;
        // Fetch from before the window so a note held into it is not lost; the
        // converter gets every event, with beats before the window earlier than
        // `start_beat`.
        let lookback = request.lookback_beats.unwrap_or(2 * request.bar_beats);
        let fetch_ns = grid.ns_at((start_beat - i64::from(lookback)) as f64).max(covered_from);
        let reply = invoke_within(kernel, &request.node, &instance, "midi_window",
            json!({"source": source, "start_ns": fetch_ns, "end_ns": end_ns, "kinds": [0x8, 0x9, 0xB]}), NOTES_WAIT, "audio node did not answer midi_window")
            .await.map_err(|e| if e.contains("unknown audio peer action") {
                format!("audio node '{}' is too old for kj audio notes (no midi_window action); restart it on a current kaijutsu-audiod", request.node)
            } else { e })?;
        let events: Vec<kaijutsu_abc::transcribe::PlayedEvent> = reply["events"].as_array().into_iter().flatten()
            .filter_map(|e| Some(kaijutsu_abc::transcribe::PlayedEvent {
                beat: grid.beat_at(e["epoch_ns"].as_u64()?),
                data: e["bytes"].as_array()?.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect(),
            })).collect();
        let transcription = kaijutsu_abc::transcribe::transcribe(&events, &kaijutsu_abc::transcribe::TranscribeOptions {
            start_beat: start_beat as f64, beats: width, beats_per_bar: request.bar_beats, grid: NOTES_GRID,
            title: Some(format!("{} bars {}", request.track, start_beat / i64::from(request.bar_beats.max(1)) + 1)),
        });
        Ok(json!({
            "node": request.node, "source": source, "track": request.track, "clock": clock,
            "start_beat": start_beat, "end_beat": end_beat, "beats": width,
            "lookback_beats": lookback, "start_ns": start_ns, "end_ns": reply["end_ns"].as_u64().unwrap_or(end_ns),
            "partial": partial, "covered_start_ns": covered_from, "covered_start_beat": grid.beat_at(covered_from),
            "events": events.len(), "notes": transcription.notes, "off_grid": transcription.off_grid,
            "lost": reply["lost"], "abc": transcription.abc, "feel": transcription.feel,
        }))
    }

    pub(super) fn audio_keep_status(&self, id: Uuid, caller: &KjCaller) -> KjResult {
        match self.audio_keeps.get(id, caller.inv.actor_id) { Ok(job) => result(job.view()), Err(e) => KjResult::Err(e) }
    }

    pub(super) async fn audio_keep(&self, node: String, source: String, generation: Uuid, seconds: u32, caller: &KjCaller) -> KjResult {
        // Every route to a node's keep commands is this house verb: the
        // generic peer invoke was retired with wire 5 (docs/devlog.md). A keep
        // with no joined context would skip the house gate, so refuse it.
        if caller.inv.context_id.is_none() {
            return KjResult::Err("kj audio keep needs a joined context".into());
        }
        let started = async {
            let info = select_node(self.kernel(), &node)?;
            let inventory = invoke_json(self.kernel(), &info, "inventory", json!({})).await?;
            pull_version(&info, &inventory)?;
            if source.starts_with("pcm:") && inventory["pcm"]["keep_available"] == false {
                return Err(format!("PCM keeps are disabled on '{}' (--hold-pcm-keep)", info.node));
            }
            self.start_keep(info, source, generation, seconds, None, owners_of(caller)).await
        }.await;
        match started {
            Ok(job) => result(job.view()),
            Err(e) => KjResult::Err(e),
        }
    }

    /// Register the job before sending. The owned worker reconciles even when
    /// the original caller or the reservation acknowledgement disappears.
    async fn start_keep(&self, info: AudioNodeInfo, source: String, generation: Uuid, seconds: u32, window: Option<KeepWindow>, owners: Vec<PrincipalId>) -> Result<Arc<Job>, String> {
        check_current(&self.kernel().audio_nodes().read(), &info)?;
        check_live(self.kernel(), &info)?;
        let id = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let job = Arc::new(Job {
            id, node: info.node.clone(), instance: info.instance.clone(), principal: info.principal, owners,
            cancel_requested: AtomicBool::new(false), worker_wake: tokio::sync::Notify::new(),
            operation: tokio::sync::Mutex::new(()),
            cancel_poller: Mutex::new(CancelPollerState::default()),
            state: Mutex::new(State { phase: "reserving", bytes: 0, hash: None, error: None,
                mime: Some(mime_for_source(&source)), protocol_error: false, attempt, retry: None, preflight: None }),
        });
        self.audio_keeps.insert(job.clone())?;
        let mut params = json!({"transfer": PULL_V1, "id": id, "attempt": attempt, "source": source,
            "generation": generation, "seconds": seconds});
        if let Some(window) = window {
            params["window"] = json!({"start_epoch_ns": window.start_epoch_ns, "end_epoch_ns": window.end_epoch_ns});
        }
        let kernel = self.kernel().clone();
        let worker = job.clone();
        let (ack, wait) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            {
                let _operation = worker.operation.lock().await;
                match invoke_json(&kernel, &info, "keep", params).await {
                    Ok(value) => {
                        if let Err(e) = observe_status(&worker, &value) { worker.protocol_error(e); }
                    }
                    Err(e) => worker.error(e),
                }
            }
            let _ = ack.send(());
            run_job(kernel, worker).await;
        });
        if wait.await.is_err() { job.error("audio keep worker stopped before acknowledgement".into()); }
        Ok(job)
    }

    /// `kj audio snapshot`: keep the same kernel-time window from every
    /// retained source of the chosen nodes, as one take. PCM windows longer
    /// than one artifact holds are kept as consecutive parts. A manifest
    /// naming every part goes to CAS, and a pointer block to the requesting
    /// context (or `into`).
    pub(super) async fn audio_snapshot(&self, request: SnapshotRequest, caller: &KjCaller) -> KjResult {
        let Some(home) = caller.inv.context_id else {
            return KjResult::Err("kj audio snapshot needs a joined context".into());
        };
        // Taking every source of every node is a deliberate act (Astra,
        // 2026-12-19), refused before any node is asked.
        if !request.all && request.nodes.is_empty() && request.sources.is_empty() {
            return KjResult::Err("kj audio snapshot needs a selection: name --node, name --source, or pass --all to take every connected node and retained source".into());
        }
        let target = match request.into.as_deref() {
            None => home,
            Some(reference) => {
                let db = self.kernel_db().lock();
                match super::refs::resolve_context_arg(Some(reference), caller, &db) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj audio snapshot: {e}")),
                }
            }
        };
        // A snapshot writes only into the caller's own context: --into may
        // name it but no other, whatever the supervisor/actor relation (Astra,
        // 2026-12-19). Checked before any node request or CAS write.
        if target != home {
            return KjResult::Err("kj audio snapshot: --into may only name this context; the pointer block is never written into another context".into());
        }
        if request.last.is_zero() || request.last > SNAPSHOT_MAX {
            return KjResult::Err(format!("--last must be above 0 and at most {} min", SNAPSHOT_MAX.as_secs() / 60));
        }
        let now_ns = epoch_now_ns();
        let end_ns = now_ns.saturating_sub(request.ago.as_nanos() as u64);
        let start_ns = end_ns.saturating_sub(request.last.as_nanos() as u64);
        let nodes = if request.nodes.is_empty() { self.kernel().audio_nodes().read().node_names() } else { request.nodes.clone() };
        if nodes.is_empty() {
            return KjResult::Err("no audio node is connected".into());
        }

        // Plan: every retained source of every node, its window trimmed to
        // what the node still holds, PCM split into parts that fit.
        let mut plan = Vec::new();
        let mut skipped = Vec::new();
        for node in &nodes {
            let (info, inventory) = match async {
                let info = select_node(self.kernel(), node)?;
                let inventory = invoke_json(self.kernel(), &info, "inventory", json!({})).await?;
                pull_version(&info, &inventory)?;
                Ok::<_, String>((info, inventory))
            }.await {
                Ok(value) => value,
                Err(e) => { skipped.push(json!({"node": node, "reason": e})); continue; }
            };
            for candidate in snapshot_candidates(&inventory) {
                if !request.sources.is_empty() && !request.sources.iter().any(|s| s == &candidate.source) { continue; }
                if candidate.source.starts_with("pcm:") && inventory["pcm"]["keep_available"] == false {
                    skipped.push(json!({"node": node, "source": candidate.source, "reason": "PCM keeps are disabled (--hold-pcm-keep)"}));
                    continue;
                }
                match plan_parts(&candidate, start_ns, end_ns, now_ns) {
                    Ok(parts) => plan.extend(parts.into_iter().map(|window| (info.clone(), candidate.clone(), window))),
                    Err(reason) => skipped.push(json!({"node": node, "source": candidate.source, "reason": reason})),
                }
            }
        }
        for wanted in &request.sources {
            if !plan.iter().any(|(_, candidate, _)| &candidate.source == wanted)
                && !skipped.iter().any(|s| s["source"].as_str() == Some(wanted.as_str()))
            {
                skipped.push(json!({"source": wanted, "reason": "not a listening source with retained data on any chosen node"}));
            }
        }
        if plan.is_empty() {
            return KjResult::Err(format!("nothing to snapshot in that window: {}", Value::Array(skipped)));
        }
        if plan.len() > SNAPSHOT_MAX_PARTS {
            return KjResult::Err(format!(
                "that window needs {} parts; one snapshot takes at most {SNAPSHOT_MAX_PARTS}. Ask for a shorter --last, or fewer --source",
                plan.len()));
        }

        // Ask for every part at once, so each source is cut before its
        // history moves on; then wait for the pulls to land in CAS.
        let owners = owners_of(caller);
        let started = futures::future::join_all(plan.iter().map(|(info, candidate, window)| {
            let seconds = (window.end_epoch_ns - window.start_epoch_ns).div_ceil(1_000_000_000).max(1) as u32;
            self.start_keep(info.clone(), candidate.source.clone(), candidate.generation, seconds, Some(*window), owners.clone())
        })).await;
        let deadline = tokio::time::Instant::now() + SNAPSHOT_WAIT;
        let mut parts = Vec::new();
        let mut pending = Vec::new();
        for ((info, candidate, window), started) in plan.into_iter().zip(started) {
            let node = info.node;
            let entry = json!({"node": node, "source": candidate.source, "label": candidate.label, "generation": candidate.generation,
                "start_epoch_ns": window.start_epoch_ns, "end_epoch_ns": window.end_epoch_ns});
            let job = match started {
                Ok(job) => job,
                Err(e) => { skipped.push(json!({"node": node, "source": candidate.source, "reason": e})); continue; }
            };
            enum Outcome { Kept(String), Failed(String), Pending(&'static str) }
            let outcome = loop {
                let (phase, hash, error, settled, protocol_error) = {
                    let state = job.state.lock();
                    (state.phase, state.hash.clone(), state.error.clone(), state.settled(), state.protocol_error)
                };
                if phase == "complete" { break Outcome::Kept(hash.expect("complete keep has a CAS hash")); }
                if settled { break Outcome::Failed(error.unwrap_or_else(|| phase.to_string())); }
                if phase == "failed" || protocol_error { break Outcome::Pending(phase); }
                if tokio::time::Instant::now() >= deadline { break Outcome::Pending(phase); }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            let mut entry = entry;
            match outcome {
                Outcome::Kept(hash) => {
                    entry["hash"] = hash.into();
                    entry["mime"] = job.state.lock().mime.into();
                    entry["bytes"] = job.state.lock().bytes.into();
                    parts.push(entry);
                }
                Outcome::Failed(reason) => {
                    entry["reason"] = reason.into();
                    skipped.push(entry);
                }
                Outcome::Pending(phase) => {
                    // Name unresolved reservations even after a lost ack or
                    // protocol error, so the owner can inspect or cancel them.
                    entry["job"] = job.id.to_string().into();
                    entry["state"] = phase.into();
                    if let Some(error) = job.state.lock().error.clone() { entry["error"] = error.into(); }
                    pending.push(entry);
                }
            }
        }
        if parts.is_empty() && pending.is_empty() {
            return KjResult::Err(format!("snapshot kept nothing: {}", Value::Array(skipped)));
        }
        let kept = |key: &'static str| parts.iter().chain(&pending).filter_map(move |p| p[key].as_u64());
        let manifest = json!({"v": 1, "kind": "audio-snapshot", "requested_at_epoch_ns": now_ns,
            "requested_by": caller.inv.principal_id.to_string(), "performer": caller.inv.actor_id.to_string(),
            "start_epoch_ns": start_ns, "end_epoch_ns": end_ns,
            "kept_start_epoch_ns": kept("start_epoch_ns").min(), "kept_end_epoch_ns": kept("end_epoch_ns").max(),
            "parts": parts, "pending": pending, "skipped": skipped});
        let manifest_hash = {
            use kaijutsu_cas::ContentStore;
            let bytes = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
            match self.kernel().cas().store(&bytes, SNAPSHOT_MIME) {
                Ok(hash) => hash.to_string(),
                Err(e) => return KjResult::Err(format!("snapshot manifest not stored: {e}")),
            }
        };
        let summary = snapshot_summary(&manifest, &manifest_hash);
        let block = match self.blocks.insert_block_marked(
            target, None, None, kaijutsu_types::Role::Asset, kaijutsu_types::BlockKind::Text, summary.clone(),
            kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain, Some(caller.inv.actor_id), None,
        ) {
            Ok(id) => id.to_key(),
            Err(e) => return KjResult::Err(format!("snapshot kept as {manifest_hash}, but its pointer block failed: {e}")),
        };
        let mut data = manifest;
        data["manifest"] = manifest_hash.into();
        data["block"] = block.into();
        KjResult::ok_with_data(summary, data)
    }

    pub(super) async fn audio_keep_retry(&self, id: Uuid, caller: &KjCaller) -> KjResult {
        let job = match self.audio_keeps.get(id, caller.inv.actor_id) { Ok(job) => job, Err(e) => return KjResult::Err(e) };
        let _operation = job.operation.lock().await;
        if job.cancel_requested.load(Ordering::Acquire) { return KjResult::Err("audio keep cancellation is pending".into()); }
        {
            let mut state = job.state.lock();
            if state.protocol_error { return KjResult::Err("audio keep reply or artifact failed validation; retry refused".into()); }
            if state.phase != "failed" || state.preflight.is_none() {
                return KjResult::Err("only a failed pull with protected material can be retried; inspect keep-status first".into());
            }
            // Record the intended rotation before contacting the daemon. An
            // unacknowledged retry must never publish the previous attempt.
            state.retry = Some(Uuid::new_v4());
            state.phase = "reserving";
        }
        job.worker_wake.notify_one();
        let retried = async {
            let info = job_attachment(self.kernel(), &job)?;
            retry_attempt(self.kernel(), &info, &job).await
        }.await;
        if let Err(e) = retried { job.error(e); }
        result(job.view())
    }

    pub(super) async fn audio_keep_cancel(&self, id: Uuid, caller: &KjCaller) -> KjResult {
        let job = match self.audio_keeps.get(id, caller.inv.actor_id) { Ok(job) => job, Err(e) => return KjResult::Err(e) };
        job.cancel_requested.store(true, Ordering::Release);
        job.worker_wake.notify_one();
        let kernel = self.kernel().clone();
        let worker = job.clone();
        if let Err(e) = tokio::spawn(async move { cancel_job(kernel, worker).await }).await {
            job.error(format!("audio cancellation worker stopped: {e}"));
        }
        result(job.view())
    }
}

async fn cancel_job(kernel: Arc<Kernel>, job: Arc<Job>) {
    let _operation = job.operation.lock().await;
    if job.state.lock().settled() { return; }
    job.state.lock().phase = "cancelling";
    let cancelled = async {
        let info = job_attachment(&kernel, &job)?;
        let reply = invoke_json(&kernel, &info, "keep_cancel", json!({"id": job.id})).await?;
        settle_cancel(&job, &reply, true)
    }.await;
    match cancelled {
        Ok(true) => (),
        Ok(false) => request_cancel_reconciler(kernel, job.clone()),
        Err(e) => {
            job.error(e);
            request_cancel_reconciler(kernel, job.clone());
        }
    }
}

fn settle_cancel(job: &Job, value: &Value, direct: bool) -> Result<bool, String> {
    reply_envelope(job, value)?;
    // Only a direct cancellation reply can settle an unknown job. It cannot
    // supply the MIME or attempt of a reservation that it never held.
    let unknown = direct && value["state"] == "cancelled" && value["protection"] == "none"
        && value["bytes"].as_u64() == Some(0) && value.get("mime").is_none()
        && value.get("attempt").is_none() && value.get("hash").is_none();
    let known = if unknown { None } else { Some(known_reply(job, value)?) };
    let mut state = job.state.lock();
    if let Some((attempt, _)) = known {
        if attempt != state.attempt && Some(attempt) != state.retry {
            return Err("audio cancellation names an unexpected attempt".into());
        }
    }
    match value["state"].as_str() {
        Some("cancelling") if value["protection"] == "ram" && value["bytes"].as_u64() == Some(0)
            && value["hash"].is_null() => Ok(false),
        Some("cancelled") if value["protection"] == "none" && value["bytes"].as_u64() == Some(0)
            && value["hash"].is_null() => {
            state.phase = if state.hash.is_some() { "complete" } else { "cancelled" };
            if state.hash.is_none() { state.bytes = 0; state.preflight = None; }
            state.error = None;
            state.retry = None;
            Ok(true)
        }
        Some("released") if value["protection"] == "none" => {
            let (attempt, bytes) = known.expect("released reply has known metadata");
            let accepted = preflight(value, bytes)?;
            if attempt != state.attempt || state.hash.as_deref() != Some(accepted.hash.as_str())
                || state.preflight.as_ref() != Some(&accepted) {
                return Err("daemon claims release without matching kernel CAS acceptance".into());
            }
            state.phase = "complete";
            state.error = None;
            Ok(true)
        }
        _ => Err("daemon did not acknowledge cancellation; job retained".into()),
    }
}

/// Only cancellation settlement is allowed here, even after a lost ACK.
async fn reconcile_cancel_once(kernel: &Arc<Kernel>, job: &Arc<Job>) -> Result<bool, String> {
    let info = job_attachment(kernel, job)?;
    let data = invoke_bytes(kernel, &info, "keep_status", json!({"id": job.id}), CHUNK_WAIT,
        "audio cancellation status timed out").await?;
    settle_cancel(job, &parse_reply(&data)?, false)
}

async fn run_cancel_reconciler(kernel: &Arc<Kernel>, job: &Arc<Job>) {
    for _ in 0..MAX_CANCEL_POLLS {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
        let _operation = job.operation.lock().await;
        if terminal(job.state.lock().phase) { return; }
        if job.state.lock().phase != "cancelling" {
            job.error("cancel reconciliation stopped: job left cancelling state".into());
            return;
        }
        match reconcile_cancel_once(kernel, job).await {
            Ok(true) => return,
            Ok(false) => continue,
            Err(error) => {
                job.error(error);
                return;
            }
        }
    }
    let _operation = job.operation.lock().await;
    if !terminal(job.state.lock().phase) {
        job.error("cancel reconciliation timed out; reservation remains unresolved".into());
    }
}

/// Explicit owner cancellation requests one cleanup poller. A duplicate request
/// while one is active records `pending`; the exiting poller hands off exactly
/// once via the same mutex, so no re-arm is lost and the normal worker can
/// never respawn it.
fn request_cancel_reconciler(kernel: Arc<Kernel>, job: Arc<Job>) {
    let start = {
        let mut poller = job.cancel_poller.lock();
        if poller.active {
            poller.pending = true;
            false
        } else {
            poller.active = true;
            true
        }
    };
    if start {
        spawn_cancel_poller(kernel, job);
    }
}

fn spawn_cancel_poller(kernel: Arc<Kernel>, job: Arc<Job>) {
    tokio::spawn(async move {
        run_cancel_reconciler(&kernel, &job).await;
        let respawn = {
            let mut poller = job.cancel_poller.lock();
            let pending = std::mem::take(&mut poller.pending);
            let respawn = pending && !terminal(job.state.lock().phase);
            if !respawn {
                poller.active = false;
            }
            respawn
        };
        if respawn {
            spawn_cancel_poller(kernel, job);
        }
    });
}

fn observe_status(job: &Job, value: &Value) -> Result<(), String> {
    let (attempt, bytes) = known_reply(job, value)?;
    let mut state = job.state.lock();
    if attempt != state.attempt { return Err("audio keep status names an unexpected attempt".into()); }
    match value["state"].as_str() {
        Some("preparing") if value["protection"] == "ram" && bytes == 0 && value["hash"].is_null()
            && state.preflight.is_none() => {
            state.phase = "preparing";
            state.error = None;
        }
        Some("failed") if value["protection"] == "none" && bytes == 0 && value["hash"].is_null()
            && state.preflight.is_none() => {
            state.phase = "failed";
            state.error = Some(value["error"].as_str().unwrap_or("audio take preparation failed").into());
        }
        Some("ready") if value["protection"] == "ram" => {
            let ready = preflight(value, bytes)?;
            if state.preflight.as_ref().is_some_and(|existing| *existing != ready) {
                return Err("audio keep changed its preflight length or hash".into());
            }
            state.preflight = Some(ready);
            state.bytes = bytes;
            state.phase = if state.hash.is_some() { "releasing" } else { "ready" };
            state.error = None;
        }
        Some("released") if value["protection"] == "none" => {
            let released = preflight(value, bytes)?;
            if state.preflight.as_ref() != Some(&released) || state.hash.as_deref() != Some(released.hash.as_str()) {
                return Err("daemon claims release without matching kernel CAS acceptance".into());
            }
            state.phase = "complete";
            state.error = None;
        }
        _ => return Err("unexpected audio keep status or protection".into()),
    }
    Ok(())
}

fn check_retry_reply(job: &Job, value: &Value) -> Result<Uuid, String> {
    let (attempt, bytes) = known_reply(job, value)?;
    if value["state"] != "ready" || value["protection"] != "ram" {
        return Err("audio retry did not retain ready bytes".into());
    }
    if job.state.lock().preflight.as_ref() != Some(&preflight(value, bytes)?) {
        return Err("audio retry changed its preflight length or hash".into());
    }
    Ok(attempt)
}

async fn retry_attempt(kernel: &Kernel, info: &AudioNodeInfo, job: &Job) -> Result<(), String> {
    let (previous, next) = {
        let state = job.state.lock();
        (state.attempt, state.retry.ok_or("no audio retry pending")?)
    };
    let check = |value: &Value| check_retry_reply(job, value).map_err(|e| { job.protocol_error(e.clone()); e });
    let status = invoke_json(kernel, info, "keep_status", json!({"id": job.id})).await?;
    match check(&status)? {
        seen if seen == next => (),
        seen if seen == previous => {
            if job.cancel_requested.load(Ordering::Acquire) { return Ok(()); }
            let reply = invoke_json(kernel, info, "keep_retry", json!({"id": job.id,
                "previous_attempt": previous, "attempt": next})).await?;
            if check(&reply)? != next {
                let e = "audio retry did not acknowledge the requested attempt".to_string();
                job.protocol_error(e.clone());
                return Err(e);
            }
        }
        _ => {
            let e = "audio retry status names an unexpected attempt".to_string();
            job.protocol_error(e.clone());
            return Err(e);
        }
    }
    let mut state = job.state.lock();
    state.attempt = next;
    state.retry = None;
    state.phase = "ready";
    state.error = None;
    Ok(())
}

async fn run_job(kernel: Arc<Kernel>, job: Arc<Job>) {
    loop {
        match job.worker_phase() {
            None => return,
            Some("failed") => {
                // A retry or cancel stores a wake permit even if it lands
                // between the phase check and registering this waiter.
                job.worker_wake.notified().await;
                continue;
            }
            Some(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
        let _operation = job.operation.lock().await;
        match job.worker_phase() {
            None => return,
            Some("failed") => continue,
            Some(_) => if let Err(e) = advance(&kernel, &job).await { job.error(e); },
        }
    }
}

async fn advance(kernel: &Arc<Kernel>, job: &Arc<Job>) -> Result<(), String> {
    {
        let state = job.state.lock();
        if state.protocol_error { return Err("audio keep reply failed protocol validation".into()); }
        if terminal(state.phase) || job.cancel_requested.load(Ordering::Acquire) { return Ok(()); }
    }
    let info = job_attachment(kernel, job)?;
    let retry_pending = job.state.lock().retry.is_some();
    if retry_pending { return retry_attempt(kernel, &info, job).await; }
    let status = invoke_json(kernel, &info, "keep_status", json!({"id": job.id})).await?;
    observe_status(job, &status).map_err(|e| { job.protocol_error(e.clone()); e })?;
    let (phase, attempt, ready) = {
        let state = job.state.lock();
        (state.phase, state.attempt, state.preflight.clone())
    };
    if job.cancel_requested.load(Ordering::Acquire) { return Ok(()); }
    if !matches!(phase, "ready" | "releasing") { return Ok(()); }
    let ready = ready.expect("ready state has a preflight");
    if phase == "ready" {
        let Ok(Ok(permit)) = tokio::time::timeout(CHUNK_WAIT, TRANSFERS.acquire()).await else { return Ok(()); };
        let mime = expected_mime(job)?;
        job.state.lock().phase = "pulling";
        let accepted: Result<String, String> = async {
            let bytes = tokio::time::timeout(TRANSFER_WAIT, pull_bytes(kernel, &info, job, attempt, &ready))
                .await.map_err(|_| "audio keep pull exceeded its transfer deadline")??;
            let owner = kernel.clone();
            let attachment = info.clone();
            let artifact = ready.clone();
            let keep = job.clone();
            tokio::task::spawn_blocking(move || {
                use kaijutsu_cas::ContentStore;
                let _permit = permit;
                check_artifact(&bytes, &artifact, mime).map_err(|failure| match failure {
                    ArtifactFailure::Integrity(e) => e.into(),
                    ArtifactFailure::Content(e) => {
                        // Retry can repair a transfer, not the same verified bytes.
                        keep.protocol_error(e.clone());
                        e
                    }
                })?;
                // Serialize publication against attachment replacement. Never
                // hold the character DB lock over CAS I/O.
                let registry = owner.audio_nodes().read();
                check_current(&registry, &attachment)?;
                check_live(&owner, &attachment)?;
                if keep.cancel_requested.load(Ordering::Acquire) { return Err("audio keep cancelled before CAS acceptance".into()); }
                let hash = owner.cas().store(&bytes, mime).map_err(|e| e.to_string())?;
                if hash.as_str() != artifact.hash { return Err("audio keep hash changed during CAS acceptance".into()); }
                Ok(hash.to_string())
            }).await.map_err(|e| e.to_string())?
        }.await;
        let mut state = job.state.lock();
        match accepted {
            Ok(hash) => { state.hash = Some(hash); state.phase = "releasing"; state.error = None; }
            Err(e) => { state.phase = "failed"; return Err(e); }
        }
    }
    if job.cancel_requested.load(Ordering::Acquire) { return Ok(()); }
    // Transport failure leaves settlement unknown. A received but malformed
    // reply is a protocol failure and must not drive another release.
    let data = invoke_bytes(kernel, &info, "keep_release", json!({"id":job.id,"attempt":attempt,"hash":ready.hash}),
        kaijutsu_types::timeout::audio_node::KERNEL_WAIT, "audio peer timed out; release acknowledgement may be pending").await?;
    parse_reply(&data).and_then(|reply| {
        if reply["state"] != "released" { return Err("daemon did not acknowledge release".into()); }
        observe_status(job, &reply)
    }).map_err(|e| { job.protocol_error(e.clone()); e })
}

async fn pull_bytes(kernel: &Kernel, info: &AudioNodeInfo, job: &Job, attempt: Uuid, ready: &Preflight) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(ready.bytes as usize);
    while (bytes.len() as u64) < ready.bytes {
        if job.cancel_requested.load(Ordering::Acquire) { return Err("audio keep cancelled during pull".into()); }
        let offset = bytes.len() as u64;
        let length = (ready.bytes - offset).min(CHUNK_BYTES);
        let chunk = invoke_bytes(kernel, info, "keep_read", json!({"id": job.id, "attempt": attempt,
            "hash": ready.hash, "offset": offset, "length": length}), CHUNK_WAIT, "audio keep chunk timed out").await?;
        if chunk.len() as u64 != length { return Err("audio keep chunk length does not match requested range".into()); }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

enum ArtifactFailure {
    Integrity(&'static str),
    Content(String),
}

fn check_artifact(data: &[u8], expected: &Preflight, mime: &str) -> Result<(), ArtifactFailure> {
    if !ALLOWED_MIMES.contains(&mime) { return Err(ArtifactFailure::Content(format!("audio keep MIME '{mime}' is not allowed"))); }
    if data.is_empty() || data.len() as u64 != expected.bytes || expected.bytes > MAX_BYTES {
        return Err(ArtifactFailure::Integrity("audio keep artifact length disagrees with its preflight"));
    }
    if kaijutsu_cas::ContentHash::from_data(data).as_str() != expected.hash {
        return Err(ArtifactFailure::Integrity("audio keep hash mismatch; protected take was not released"));
    }
    if mime == kaijutsu_audio::PCM_WAV_MIME {
        let parsed = kaijutsu_audio::parse_pcm_wav(data)
            .map_err(|e| ArtifactFailure::Content(format!("audio keep is not a PCM WAV: {e}")))?;
        let manifest: Value = parsed.manifest.as_deref().map(serde_json::from_slice).transpose()
            .map_err(|e| ArtifactFailure::Content(format!("audio keep KJPC manifest is not JSON: {e}")))?
            .ok_or_else(|| ArtifactFailure::Content("audio keep has no KJPC manifest".into()))?;
        if manifest["kind"] != "pcm-wav" {
            return Err(ArtifactFailure::Content("audio keep manifest kind is not pcm-wav".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::argv;
    use crate::kj::test_helpers::character_row;

    /// Attach a fake audio daemon: `sender` receives the kernel's requests.
    fn attach_node(d: &crate::kj::KjDispatcher, node: &str, instance: &str, sender: Option<tokio::sync::mpsc::Sender<AudioRequest>>) {
        let sender = sender.unwrap_or_else(|| tokio::sync::mpsc::channel(1).0);
        let existing = d.kernel().kernel_db().lock().get_character_by_name(node).unwrap().map(|c| c.principal_id);
        let principal = existing.unwrap_or_else(|| {
            let principal = kaijutsu_types::PrincipalId::new();
            d.kernel().kernel_db().lock().insert_character(&character_row(principal, node.to_string())).unwrap();
            principal
        });
        d.kernel().audio_nodes().write().attach(node, instance, principal, sender).unwrap();
    }

    #[tokio::test]
    async fn instance_selection_rejects_ambiguous_nodes() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        for instance in ["one", "two"] { attach_node(&d, "audio/test", instance, None); }
        assert!(select_instance(d.kernel(), "audio/test").await.unwrap_err().contains("2 connected instances"));
    }

    #[tokio::test]
    async fn old_job_never_invokes_replacement_instance() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        attach_node(&d, "audio/test", "replacement", Some(sender));
        assert!(invoke(d.kernel(), "audio/test", "original", "keep_release", json!({})).await.is_err());
        assert!(receiver.try_recv().is_err());
    }

    /// Only the closed action set reaches a daemon; nothing is sent for anything else.
    #[tokio::test]
    async fn actions_outside_the_closed_set_are_refused_before_sending() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        for action in ["switch_context", "open_editor", "keep ", "KEEP", "", "shell"] {
            let err = invoke(d.kernel(), "audio/test", "one", action, json!({})).await.unwrap_err().to_string();
            assert!(err.contains("not an audio node action"), "{action:?}: {err}");
        }
        assert!(receiver.try_recv().is_err(), "a refused action must not reach the daemon");
    }

    /// A token answers only for the node and the live character it was attached as.
    #[tokio::test]
    async fn a_reused_instance_token_never_reaches_another_node_or_a_stranger() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/other", "tok", Some(sender));
        let err = invoke(d.kernel(), "audio/test", "tok", "inventory", json!({})).await.unwrap_err().to_string();
        assert!(err.contains("disconnected"), "a token of another node: {err}");

        // Attached by a principal that is not a character: refused at send.
        let (sender, mut stranger_rx) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        d.kernel().audio_nodes().write().attach("audio/test", "stranger", kaijutsu_types::PrincipalId::new(), sender).unwrap();
        let err = invoke(d.kernel(), "audio/test", "stranger", "inventory", json!({})).await.unwrap_err().to_string();
        assert!(err.contains("live character"), "{err}");
        assert!(receiver.try_recv().is_err() && stranger_rx.try_recv().is_err(), "nothing was sent");
    }

    /// A node whose character is retired after it attached is sent nothing:
    /// the attach checked a live character and every send checks again, so a
    /// retire racing an attach leaves stale presence, never a working node.
    #[tokio::test]
    async fn a_node_retired_after_attach_is_sent_nothing() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let principal = d.kernel().kernel_db().lock().get_character_by_name("audio/test").unwrap().unwrap().principal_id;
        assert!(d.kernel().kernel_db().lock().retire_character(principal, 1).unwrap());
        for action in ["inventory", "keep", "keep_status", "keep_release"] {
            let err = invoke(d.kernel(), "audio/test", "one", action, json!({})).await.unwrap_err().to_string();
            assert!(err.contains("live character"), "{action}: {err}");
        }
        assert!(receiver.try_recv().is_err(), "a retired node must receive nothing");
    }

    /// After a restarted daemon displaces its old instance, a job still naming
    /// the old instance reaches neither connection, and new work selects the
    /// new one.
    #[tokio::test]
    async fn a_displaced_instance_is_sent_nothing() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "old", Some(old_tx));
        let principal = d.kernel().kernel_db().lock().get_character_by_name("audio/test").unwrap().unwrap().principal_id;
        let (new_tx, mut new_rx) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        d.kernel().attach_audio_node("audio/test", "new", principal, new_tx).unwrap();

        let err = invoke(d.kernel(), "audio/test", "old", "keep_status", json!({})).await.unwrap_err().to_string();
        assert!(err.contains("disconnected"), "{err}");
        assert!(old_rx.try_recv().is_err() && new_rx.try_recv().is_err(), "nothing was sent");
        assert_eq!(select_instance(d.kernel(), "audio/test").await.unwrap(), "new");
    }

    #[tokio::test]
    async fn stale_same_instance_attach_cannot_answer_in_flight_inventory() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel::<AudioRequest>(1);
        let (new_tx, mut new_rx) = tokio::sync::mpsc::channel::<AudioRequest>(1);
        attach_node(&d, "audio/test", "one", Some(old_tx));
        let inventory = json!({"transfer": "pull-v1"});
        let (stale, ()) = tokio::join!(
            invoke(d.kernel(), "audio/test", "one", "inventory", json!({})),
            async {
                let request = tokio::time::timeout(Duration::from_secs(1), old_rx.recv()).await.unwrap().unwrap();
                assert_eq!(request.action, "inventory");
                attach_node(&d, "audio/test", "one", Some(new_tx));
                request.reply.send(Ok(serde_json::to_vec(&inventory).unwrap())).unwrap();
            },
        );
        let (current, ()) = tokio::join!(
            invoke(d.kernel(), "audio/test", "one", "inventory", json!({})),
            async {
                let request = tokio::time::timeout(Duration::from_secs(1), new_rx.recv()).await.unwrap().unwrap();
                assert_eq!(request.action, "inventory");
                request.reply.send(Ok(serde_json::to_vec(&inventory).unwrap())).unwrap();
            },
        );
        assert_eq!(current.unwrap(), inventory);
        assert!(stale.is_err(), "accepted an inventory reply from a displaced attachment: {stale:?}");
    }

    fn test_job(principal: PrincipalId, owners: Vec<PrincipalId>, phase: &'static str) -> Arc<Job> {
        Arc::new(Job { id: Uuid::new_v4(), node: "audio/test".into(), instance: "one".into(), principal, owners,
            cancel_requested: AtomicBool::new(false), worker_wake: tokio::sync::Notify::new(),
            operation: tokio::sync::Mutex::new(()),
            cancel_poller: Mutex::new(CancelPollerState::default()),
            state: Mutex::new(State { phase, bytes: 0, hash: None, error: None,
                mime: Some(kaijutsu_audio::MIDI_HISTORY_MIME), protocol_error: false,
                attempt: Uuid::new_v4(), retry: None, preflight: None }),
        })
    }

    fn response(id: Uuid, attempt: Uuid, state: &str, mime: &str, artifact: Option<&Preflight>) -> Value {
        json!({"transfer": PULL_V1, "id": id, "attempt": attempt, "state": state, "mime": mime,
            "bytes": artifact.map_or(0, |a| a.bytes), "hash": artifact.map(|a| &a.hash), "error": null,
            "protection": if matches!(state, "cancelled" | "released" | "failed") { "none" } else { "ram" }})
    }

    fn artifact(bytes: &[u8]) -> Preflight {
        Preflight { bytes: bytes.len() as u64, hash: kaijutsu_cas::ContentHash::from_data(bytes).to_string() }
    }

    fn validate_artifact(data: &[u8], expected: &Preflight, mime: &str) -> Result<(), String> {
        check_artifact(data, expected, mime).map_err(|failure| match failure {
            ArtifactFailure::Integrity(e) => e.into(),
            ArtifactFailure::Content(e) => e,
        })
    }

    fn answer(request: AudioRequest, value: Value) {
        request.reply.send(Ok(serde_json::to_vec(&value).unwrap())).unwrap();
    }

    fn params(request: &AudioRequest) -> Value { serde_json::from_slice(&request.params).unwrap() }

    fn uuid(value: &Value) -> Uuid { value.as_str().unwrap().parse().unwrap() }

    #[tokio::test]
    async fn old_daemon_is_refused_before_reservation() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let (refused, ()) = tokio::join!(
            d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller),
            async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "inventory");
                answer(request, json!({"sources": []}));
            },
        );
        assert!(err_text(refused).contains("upgrade kaijutsu-audiod"));
        assert!(receiver.try_recv().is_err());
        assert!(d.audio_keeps.0.lock().is_empty());
    }

    #[tokio::test]
    async fn held_pcm_is_refused_before_reservation() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let (refused, ()) = tokio::join!(
            d.audio_keep("audio/test".into(), "pcm:mic".into(), Uuid::new_v4(), 1, &caller),
            async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "inventory");
                answer(request, json!({"transfer": PULL_V1, "pcm": {"keep_available": false}}));
            },
        );
        assert!(err_text(refused).contains("--hold-pcm-keep"));
        assert!(receiver.try_recv().is_err());
        assert!(d.audio_keeps.0.lock().is_empty());
    }

    #[tokio::test]
    async fn publication_precedes_release_and_repeated_step_is_safe() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, Vec::new(), "preparing");
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let cas = d.kernel().cas().clone();
        let payload = vec![42; CHUNK_BYTES as usize + 13];
        let ready = artifact(&payload);
        let hash = kaijutsu_cas::ContentHash::from_str_checked(&ready.hash).unwrap();
        let fixture = async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
            answer(request, response(id, attempt, "ready", mime, Some(&ready)));
            for (offset, length) in [(0, CHUNK_BYTES), (CHUNK_BYTES, 13)] {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_read");
                assert_eq!(params(&request), json!({"id":id,"attempt":attempt,"offset":offset,"length":length,"hash":ready.hash}));
                assert!(!cas.exists(&hash));
                request.reply.send(Ok(payload[offset as usize..(offset + length) as usize].to_vec())).unwrap();
            }
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            assert_eq!(params(&request), json!({"id":id,"attempt":attempt,"hash":ready.hash}));
            assert_eq!(cas.retrieve(&hash).unwrap().unwrap(), payload);
            // The daemon released the bytes, but the ack was lost.
            drop(request);
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            answer(request, response(id, attempt, "released", mime, Some(&ready)));
        };
        let caller = async {
            assert!(advance(d.kernel(), &job).await.is_err());
            {
                let state = job.state.lock();
                assert_eq!(state.phase, "releasing");
                assert!(!state.protocol_error, "a lost ACK is not a definitive refusal");
            }
            advance(d.kernel(), &job).await.unwrap();
        };
        tokio::join!(caller, fixture);
        assert_eq!(job.state.lock().phase, "complete");
    }

    #[tokio::test]
    async fn malformed_release_ack_quarantines_an_accepted_take() {
        use kaijutsu_cas::ContentStore;
        let mut not_quarantined = Vec::new();
        for case in ["wrong state", "wrong id", "wrong attempt", "invalid JSON"] {
            let d = crate::kj::test_helpers::test_dispatcher().await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
            attach_node(&d, "audio/test", "one", Some(sender));
            let principal = select_node(d.kernel(), "audio/test").unwrap().principal;
            let job = test_job(principal, Vec::new(), "preparing");
            let (id, attempt) = (job.id, job.state.lock().attempt);
            let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
            let payload = b"take";
            let ready = artifact(payload);
            let hash = kaijutsu_cas::ContentHash::from_data(payload);
            let (result, ()) = tokio::join!(advance(d.kernel(), &job), async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status");
                answer(request, response(id, attempt, "ready", mime, Some(&ready)));
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_read");
                request.reply.send(Ok(payload.to_vec())).unwrap();
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_release");
                assert_eq!(params(&request), json!({"id": id, "attempt": attempt, "hash": ready.hash}));
                assert!(d.kernel().cas().exists(&hash), "release follows CAS acceptance");
                let reply = match case {
                    "wrong state" => response(id, attempt, "ready", mime, Some(&ready)),
                    "wrong id" => response(Uuid::new_v4(), attempt, "released", mime, Some(&ready)),
                    "wrong attempt" => response(id, Uuid::new_v4(), "released", mime, Some(&ready)),
                    "invalid JSON" => { request.reply.send(Ok(b"{".to_vec())).unwrap(); return; }
                    _ => unreachable!(),
                };
                answer(request, reply);
            });
            assert!(result.is_err(), "{case} was accepted");
            let state = job.state.lock();
            assert_eq!(state.hash.as_deref(), Some(hash.as_str()), "{case} lost CAS acceptance");
            assert_ne!(state.phase, "complete", "{case} pretended to settle");
            if !state.protocol_error { not_quarantined.push(case); }
            assert!(receiver.try_recv().is_err());
        }
        assert!(not_quarantined.is_empty(), "definitive reply mismatches left jobs polling: {not_quarantined:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn parked_recoverable_failure_does_not_schedule_a_poll() {
        use std::{future::Future, task::{Context, Wake, Waker}};
        struct Tick(AtomicBool);
        impl Wake for Tick {
            fn wake(self: Arc<Self>) { self.0.store(true, Ordering::Release); }
        }
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let job = test_job(PrincipalId::new(), Vec::new(), "failed");
        job.state.lock().preflight = Some(artifact(b"take"));
        let tick = Arc::new(Tick(AtomicBool::new(false)));
        let waker = Waker::from(tick.clone());
        let mut worker = std::pin::pin!(run_job(d.kernel().clone(), job.clone()));
        let _ = worker.as_mut().poll(&mut Context::from_waker(&waker));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!tick.0.load(Ordering::Acquire), "parked failure still wakes its worker to poll");
        assert_eq!(job.state.lock().phase, "failed");
        assert_eq!(job.state.lock().preflight, Some(artifact(b"take")));
    }

    #[test]
    fn streaming_accept_checks_length_and_hash() {
        let midi = kaijutsu_audio::MIDI_HISTORY_MIME;
        let take = artifact(b"take");
        assert!(validate_artifact(b"short?", &take, midi).unwrap_err().contains("length"));
        assert!(validate_artifact(b"fake", &take, midi).unwrap_err().contains("hash mismatch"));
        assert!(validate_artifact(b"take", &take, "text/html").unwrap_err().contains("not allowed"));
        validate_artifact(b"take", &take, midi).unwrap();
    }

    #[test]
    fn replies_must_match_id_bytes_and_server_owned_midi_mime() {
        let id = Uuid::new_v4();
        let midi = kaijutsu_audio::MIDI_HISTORY_MIME;
        assert!(validate_reply(&json!({"id":Uuid::new_v4(),"bytes":1,"mime":midi}), id, midi).is_err());
        assert!(validate_reply(&json!({"id":id,"bytes":MAX_BYTES+1,"mime":midi}), id, midi).is_err());
        assert!(validate_reply(&json!({"id":id,"bytes":3}), id, midi).is_err(), "a MIDI reply must declare its MIME");
        assert_eq!(validate_reply(&json!({"id":id,"bytes":3,"mime":midi}), id, midi).unwrap(), 3);
        assert!(validate_reply(&json!({"id":id,"bytes":3,"mime":kaijutsu_audio::PCM_WAV_MIME}), id, midi).is_err());
        assert!(validate_reply(&json!({"id":id,"bytes":3,"mime":"text/html"}), id, midi).is_err());
        assert!(validate_reply(&json!({"id":id,"bytes":3,"mime":7}), id, midi).is_err());
        assert!(validate_reply(&json!({"id":id,"bytes":3,"mime":null}), id, midi).is_err());
    }

    #[test]
    fn active_jobs_are_bounded() {
        let jobs = KeepJobs::default();
        for index in 0..=MAX_ACTIVE {
            let job = test_job(PrincipalId::new(), Vec::new(), "pulling");
            let mut claim = response(job.id, job.state.lock().attempt, "preparing", kaijutsu_audio::MIDI_HISTORY_MIME, None);
            claim["upload_path"] = json!("/work/untrusted/capture.json");
            assert!(reply_envelope(&job, &claim).is_err());
            assert_eq!(jobs.insert(job).is_ok(), index < MAX_ACTIVE);
        }
    }

    // ── A keep belongs to the actor and requester that started it ─────────

    /// A caller whose actor is `actor`, working for `requester`, on a fresh
    /// session with no context: a reconnect is a new session, never a new owner.
    fn caller_as(actor: PrincipalId, requester: PrincipalId) -> crate::kj::KjCaller {
        crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(requester, Some(kaijutsu_types::ContextId::new()), kaijutsu_types::SessionId::new()).with_actor(actor, None),
        )
    }

    /// A caller for direct parsed dispatch: a real context performed by `actor`
    /// with a House binding, while `actor` and `requester` stay exactly as
    /// given so the keep ownership assertions are unchanged.
    fn house_caller_as(
        d: &crate::kj::KjDispatcher,
        actor: PrincipalId,
        requester: PrincipalId,
    ) -> crate::kj::KjCaller {
        let ctx = crate::kj::test_helpers::register_context(d, None, None, actor);
        d.kernel_db().lock().update_performer(ctx, Some(actor)).unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(requester, Some(ctx), kaijutsu_types::SessionId::new())
                .with_actor(actor, None),
        )
    }

    fn err_text(result: KjResult) -> String {
        match result { KjResult::Err(e) => e, other => panic!("expected a refusal, got {other:?}") }
    }

    /// Only the job's own actor or requester reads or controls it. Anyone
    /// else, a sibling actor working for the same requester included, gets
    /// the answer an unknown id gets: no state, node, hash or error leaks,
    /// nothing reaches the daemon and nothing changes.
    #[tokio::test]
    async fn keep_controls_answer_only_the_jobs_owners() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (person, model, sibling) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, vec![model, person], "failed");
        job.state.lock().preflight = Some(artifact(b"take"));
        let id = job.id;
        let attempt = job.state.lock().attempt;
        d.audio_keeps.insert(job.clone()).unwrap();

        let unknown = Uuid::new_v4();
        let as_unknown = err_text(d.dispatch_audio(&argv(&["keep-status", &unknown.to_string()]), &house_caller_as(&d, model, person)).await)
            .replace(&unknown.to_string(), &id.to_string());
        for stranger in [house_caller_as(&d, sibling, person), house_caller_as(&d, sibling, sibling), house_caller_as(&d, PrincipalId::new(), model)] {
            for verb in ["keep-status", "keep-retry", "keep-cancel"] {
                let err = err_text(d.dispatch_audio(&argv(&[verb, &id.to_string()]), &stranger).await);
                assert_eq!(err, as_unknown, "{verb} by a stranger must read as an unknown id");
            }
        }
        assert!(receiver.try_recv().is_err(), "a stranger's control must not reach the daemon");
        assert_eq!(job.state.lock().phase, "failed", "nothing changed");
        assert!(!job.cancel_requested.load(Ordering::Acquire) && job.state.lock().retry.is_none());

        // The actor reads it from a new session (a reconnect)...
        let view = d.dispatch_audio(&argv(&["keep-status", &id.to_string()]), &house_caller_as(&d, model, person)).await;
        assert!(view.is_ok(), "{view:?}");

        // ...and the requester, acting directly, cancels it.
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_cancel");
            answer(request, response(id, attempt, "cancelled", kaijutsu_audio::MIDI_HISTORY_MIME, None));
        });
        let cancelled = d.dispatch_audio(&argv(&["keep-cancel", &id.to_string()]), &house_caller_as(&d, person, person)).await;
        assert!(cancelled.is_ok(), "{cancelled:?}");
        daemon.await.unwrap();
        assert_eq!(job.state.lock().phase, "cancelled");
    }

    /// A job with no recorded owner answers nobody.
    #[tokio::test]
    async fn a_job_without_owners_answers_nobody() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let job = test_job(PrincipalId::new(), Vec::new(), "failed");
        d.audio_keeps.insert(job.clone()).unwrap();
        let who = PrincipalId::new();
        for verb in ["keep-status", "keep-retry", "keep-cancel"] {
            let err = err_text(d.dispatch_audio(&argv(&[verb, &job.id.to_string()]), &house_caller_as(&d, who, who)).await);
            assert!(err.contains("unknown audio keep"), "{verb}: {err}");
        }
        assert_eq!(job.state.lock().phase, "failed");
    }

    /// `kj audio keep` freezes the invocation's actor and requester as the
    /// owners; a sibling actor of the same requester cannot read the job.
    #[tokio::test]
    async fn keep_records_its_actor_and_requester_as_owners() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "inventory");
            answer(request, inventory_fixture());
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let value = params(&request);
            assert_eq!(value["transfer"], PULL_V1);
            assert!(value.get("upload_path").is_none());
            answer(request, response(uuid(&value["id"]), uuid(&value["attempt"]), "preparing", kaijutsu_audio::MIDI_HISTORY_MIME, None));
            receiver
        });
        let (person, model, sibling) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let generation = Uuid::new_v4().to_string();
        let kept = d.dispatch_audio(
            &argv(&["keep", "--node", "audio/test", "--source", "s", "--generation", &generation, "--seconds", "1"]),
            &house_caller_as(&d, model, person),
        ).await;
        let _receiver = daemon.await.unwrap();
        let view = match &kept { KjResult::Ok { data: Some(view), .. } => view.clone(), _ => panic!("keep failed: {kept:?}") };
        let id: Uuid = view["id"].as_str().unwrap().parse().unwrap();
        let job = d.audio_keeps.0.lock().get(&id).cloned().unwrap();
        assert_eq!(job.owners, [model, person]);
        assert!(!d.dispatch_audio(&argv(&["keep-status", &id.to_string()]), &house_caller_as(&d, sibling, person)).await.is_ok());
        assert!(d.dispatch_audio(&argv(&["keep-status", &id.to_string()]), &house_caller_as(&d, person, person)).await.is_ok());
    }

    #[tokio::test]
    async fn a_keep_with_no_joined_context_is_refused_before_any_peer_call() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let person = PrincipalId::new();
        let caller = crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(person, None, kaijutsu_types::SessionId::new()).with_actor(person, None),
        );
        let refused = d.audio_keep("audio/test".into(), "pcm:bluebox:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(refused.message().contains("joined context"), "{}", refused.message());
        assert!(receiver.try_recv().is_err(), "no peer call without a context");
        assert!(d.audio_keeps.0.lock().is_empty(), "no job slot either");
    }

    /// A minimal PCM take: 48 kHz mono i16, four frames, and a KJPC chunk.
    fn test_pcm_wav(manifest: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"WAVE");
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes()); // PCM
        body.extend_from_slice(&1u16.to_le_bytes()); // mono
        body.extend_from_slice(&48_000u32.to_le_bytes());
        body.extend_from_slice(&96_000u32.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&16u16.to_le_bytes());
        body.extend_from_slice(b"data");
        body.extend_from_slice(&8u32.to_le_bytes());
        body.extend_from_slice(&[0, 0, 1, 0, 2, 0, 3, 0]);
        body.extend_from_slice(b"KJPC");
        body.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        body.extend_from_slice(manifest);
        if manifest.len() % 2 == 1 { body.push(0); }
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
        wav.extend_from_slice(&body);
        wav
    }

    #[test]
    fn a_pcm_pull_must_be_a_wav_with_a_pcm_manifest() {
        let check = |bytes: &[u8]| validate_artifact(bytes, &artifact(bytes), kaijutsu_audio::PCM_WAV_MIME);
        assert!(check(&test_pcm_wav(br#"{"kind":"pcm-wav"}"#)).is_ok());
        assert!(check(b"not a wav at all").unwrap_err().contains("not a PCM WAV"));
        assert_eq!(check(&test_pcm_wav(br#"{"kind":"midi"}"#)).unwrap_err(), "audio keep manifest kind is not pcm-wav");
        assert!(check(&test_pcm_wav(b"{oops")).unwrap_err().contains("not JSON"));
    }

    #[tokio::test]
    async fn correctly_hashed_invalid_pcm_cannot_retry_but_can_cancel() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let principal = select_node(d.kernel(), "audio/test").unwrap().principal;
        let job = test_job(principal, vec![owner], "preparing");
        let mime = kaijutsu_audio::PCM_WAV_MIME;
        job.state.lock().mime = Some(mime);
        d.audio_keeps.insert(job.clone()).unwrap();
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let payload = test_pcm_wav(br#"{"kind":"midi"}"#);
        let ready = artifact(&payload);
        let hash = kaijutsu_cas::ContentHash::from_data(&payload);
        let (result, ()) = tokio::join!(advance(d.kernel(), &job), async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            answer(request, response(id, attempt, "ready", mime, Some(&ready)));
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_read");
            request.reply.send(Ok(payload)).unwrap();
        });
        assert_eq!(result.unwrap_err(), "audio keep manifest kind is not pcm-wav");
        assert!(!d.kernel().cas().exists(&hash));
        assert_eq!(job.state.lock().preflight.as_ref(), Some(&ready));
        assert!(receiver.try_recv().is_err(), "rejected take must not be released");

        let refused = tokio::select! {
            result = d.audio_keep_retry(id, &caller) => result,
            request = receiver.recv() => panic!("retry sent {} for an unchanged, structurally invalid take", request.unwrap().action),
        };
        assert!(!refused.is_ok(), "invalid immutable take was eligible for retry");
        let (cancelled, ()) = tokio::join!(d.audio_keep_cancel(id, &caller), async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_cancel");
            answer(request, response(id, attempt, "cancelled", mime, None));
        });
        assert!(cancelled.is_ok());
        assert_eq!(job.state.lock().phase, "cancelled");
        assert!(!d.kernel().cas().exists(&hash));
    }

    #[tokio::test]
    async fn a_pcm_keep_publishes_wav_to_cas_and_releases() {
        use kaijutsu_cas::ContentStore;
        let payload = test_pcm_wav(br#"{"kind":"pcm-wav","v":1}"#);
        let hash = kaijutsu_cas::ContentHash::from_data(&payload);
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let daemon_payload = payload.clone();
        let (actions, daemon) = serve_fixture_node(&d, move |params| {
            assert_eq!(params["source"], "pcm:bluebox:0");
            daemon_payload.clone()
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "pcm:bluebox:0".into(), Uuid::new_v4(), 10, &caller).await;
        let id = result_id(kept);
        wait_phase(&d.audio_keeps.get(id, person).unwrap(), "complete").await;
        assert_eq!(*actions.lock(), ["inventory", "keep", "keep_status", "keep_read", "keep_release"]);
        assert_eq!(d.kernel().cas().inspect(&hash).unwrap().unwrap().mime_type, kaijutsu_audio::PCM_WAV_MIME);
        assert_eq!(d.kernel().cas().retrieve(&hash).unwrap().unwrap(), payload);
        daemon.abort();
    }

    fn inventory_fixture() -> Value {
        json!({
            "transfer": PULL_V1,
            "ports": [{"address": "36:0", "client_name": "KeyStep Pro"}],
            "sources": [
                {"address": "36:0", "generation": "00000000-0000-0000-0000-000000000036", "listening": true, "retained_events": 900, "covered_seconds": 600.0},
                {"address": "32:0", "generation": "00000000-0000-0000-0000-000000000032", "listening": true, "retained_events": 0, "covered_seconds": 600.0},
            ],
            "pcm": {"sources": [
                {"address": "pcm:bluebox:0", "generation": "00000000-0000-0000-0000-0000000000b1", "listening": true, "covered_seconds": 300.0, "max_keep_seconds": 43},
                {"address": "pcm:off:0", "generation": "00000000-0000-0000-0000-0000000000b2", "listening": false, "covered_seconds": 10.0, "max_keep_seconds": 43},
            ]},
        })
    }

    #[test]
    fn snapshot_candidates_are_listening_sources_that_hold_something() {
        let candidates = snapshot_candidates(&inventory_fixture());
        let names: Vec<_> = candidates.iter().map(|c| (c.source.as_str(), c.label.as_str(), c.max_part_seconds)).collect();
        assert_eq!(names, [("36:0", "KeyStep Pro", None), ("pcm:bluebox:0", "pcm:bluebox:0", Some(43))],
            "a MIDI port with nothing retained and a stopped input are left out");
    }

    #[test]
    fn plan_parts_trims_to_coverage_and_splits_pcm() {
        let s = 1_000_000_000u64;
        let now = 10_000 * s;
        let pcm = SnapshotCandidate { source: "pcm:bluebox:0".into(), label: "x".into(), generation: Uuid::nil(), covered_seconds: 300.0, max_part_seconds: Some(43) };
        // 2 min ending now: three parts of 42 s, 42 s and 36 s.
        let parts = plan_parts(&pcm, now - 120 * s, now, now).unwrap();
        let lengths: Vec<u64> = parts.iter().map(|w| (w.end_epoch_ns - w.start_epoch_ns) / s).collect();
        assert_eq!(lengths, [42, 42, 36]);
        assert_eq!(parts.first().unwrap().start_epoch_ns, now - 120 * s);
        assert_eq!(parts.last().unwrap().end_epoch_ns, now);
        assert!(parts.windows(2).all(|w| w[0].end_epoch_ns == w[1].start_epoch_ns), "parts are contiguous");
        // 10 min asked of 5 min retained: kept from the oldest retained moment.
        let parts = plan_parts(&pcm, now - 600 * s, now, now).unwrap();
        assert!(parts[0].start_epoch_ns > now - 300 * s && parts[0].start_epoch_ns < now - 299 * s);
        // Wholly older than coverage: refused with the reason.
        assert!(plan_parts(&pcm, now - 900 * s, now - 400 * s, now).unwrap_err().contains("only the last"));
        let midi = SnapshotCandidate { max_part_seconds: None, covered_seconds: 600.0, ..pcm };
        assert_eq!(plan_parts(&midi, now - 300 * s, now - 30 * s, now).unwrap().len(), 1, "MIDI is one part");
    }

    #[test]
    fn spans_parse_seconds_minutes_and_hours() {
        assert_eq!(super::super::audio::parse_span_for_test("90").unwrap(), Duration::from_secs(90));
        assert_eq!(super::super::audio::parse_span_for_test("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(super::super::audio::parse_span_for_test("1.5h").unwrap(), Duration::from_secs(5400));
        assert!(super::super::audio::parse_span_for_test("2 weeks").is_err());
        assert!(super::super::audio::parse_span_for_test("-1m").is_err());
    }

    #[tokio::test]
    async fn a_snapshot_keeps_every_source_in_parts_and_points_from_the_caller() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let keeps = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = keeps.clone();
        let (_, daemon) = serve_fixture_node(&d, move |params| {
            seen.lock().push(params.clone());
            let start = params["window"]["start_epoch_ns"].as_u64().expect("a snapshot keep names its window");
            if params["source"].as_str().unwrap().starts_with("pcm:") {
                test_pcm_wav(format!(r#"{{"kind":"pcm-wav","start":{start}}}"#).as_bytes())
            } else {
                format!(r#"{{"kind":"midi-history","start":{start}}}"#).into_bytes()
            }
        });
        let person = PrincipalId::new();
        let ctx = crate::kj::test_helpers::register_context(&d, Some("rack-player"), None, person);
        d.block_store().create_document(ctx, kaijutsu_types::DocKind::Conversation, None).expect("create_document");
        let caller = crate::kj::test_helpers::caller_with_context(ctx);
        let taken = d.audio_snapshot(SnapshotRequest { nodes: vec![], sources: vec![], last: Duration::from_secs(120), ago: Duration::from_secs(30), into: None, all: true }, &caller).await;
        let KjResult::Ok { data: Some(data), .. } = &taken else { panic!("snapshot failed: {taken:?}") };
        daemon.abort();

        // One MIDI part and three PCM parts, all cut from one window.
        let parts = data["parts"].as_array().unwrap();
        assert_eq!(parts.iter().filter(|p| p["source"] == "36:0").count(), 1);
        assert_eq!(parts.iter().filter(|p| p["source"] == "pcm:bluebox:0").count(), 3);
        let start = data["start_epoch_ns"].as_u64().unwrap();
        let end = data["end_epoch_ns"].as_u64().unwrap();
        assert_eq!(end - start, 120_000_000_000);
        assert_eq!(parts.iter().map(|p| p["end_epoch_ns"].as_u64().unwrap()).max(), Some(end));
        assert!(keeps.lock().iter().all(|k| k["window"].is_object()));
        for part in parts {
            let hash: kaijutsu_cas::ContentHash = part["hash"].as_str().unwrap().parse().unwrap();
            assert_eq!(d.kernel().cas().inspect(&hash).unwrap().unwrap().mime_type, part["mime"].as_str().unwrap());
        }
        // The manifest is in CAS, and the pointer block is in the caller's context.
        let manifest: kaijutsu_cas::ContentHash = data["manifest"].as_str().unwrap().parse().unwrap();
        assert_eq!(d.kernel().cas().inspect(&manifest).unwrap().unwrap().mime_type, SNAPSHOT_MIME);
        let blocks = d.blocks.block_snapshots(ctx).unwrap();
        let pointer = blocks.iter().find(|b| b.content.contains(data["manifest"].as_str().unwrap())).expect("pointer block in the caller's context");
        assert_eq!(pointer.role, kaijutsu_types::Role::Asset);
        assert!(pointer.content.contains("KeyStep Pro"), "{}", pointer.content);
        assert_eq!(data["kept_end_epoch_ns"], data["end_epoch_ns"]);
    }

    #[tokio::test]
    async fn a_snapshot_names_unmatched_sources_and_refuses_too_many_parts() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                assert_eq!(request.action, "inventory", "nothing is kept when the plan is refused");
                let mut inventory = inventory_fixture();
                inventory["pcm"]["sources"][0]["covered_seconds"] = json!(3600.0);
                let _ = request.reply.send(Ok(serde_json::to_vec(&inventory).unwrap()));
            }
        });
        let person = PrincipalId::new();
        let ctx = crate::kj::test_helpers::register_context(&d, Some("p"), None, person);
        let caller = crate::kj::test_helpers::caller_with_context(ctx);
        let refused = d.audio_snapshot(SnapshotRequest { nodes: vec![], sources: vec!["nope:0".into()], last: Duration::from_secs(60), ago: Duration::ZERO, into: None, all: false }, &caller).await;
        assert!(refused.message().contains("nope:0") && refused.message().contains("not a listening source"), "{}", refused.message());
        let refused = d.audio_snapshot(SnapshotRequest { nodes: vec![], sources: vec!["pcm:bluebox:0".into()], last: Duration::from_secs(30 * 60), ago: Duration::ZERO, into: None, all: false }, &caller).await;
        assert!(refused.message().contains("at most 32"), "{}", refused.message());
    }

    /// A fake node that records every action it is asked and answers a
    /// snapshot's inventory and keeps just enough to complete one take.
    fn recording_node(d: &crate::kj::KjDispatcher) -> Arc<Mutex<Vec<String>>> {
        serve_fixture_node(d, |_| br#"{"kind":"midi-history"}"#.to_vec()).0
    }

    fn serve_fixture_node(d: &crate::kj::KjDispatcher, payload: impl Fn(&Value) -> Vec<u8> + Send + 'static)
        -> (Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use kaijutsu_cas::ContentStore;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(64);
        attach_node(d, "audio/test", "one", Some(sender));
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = actions.clone();
        let cas = d.kernel().cas().clone();
        let task = tokio::spawn(async move {
            let mut takes = BTreeMap::new();
            while let Some(request) = receiver.recv().await {
                seen.lock().push(request.action.clone());
                let p = params(&request);
                let reply = match request.action.as_str() {
                    "inventory" => inventory_fixture(),
                    "keep" => {
                        assert_eq!(p["transfer"], PULL_V1);
                        assert!(p.get("upload_path").is_none());
                        let id = uuid(&p["id"]);
                        let attempt = uuid(&p["attempt"]);
                        let mime = mime_for_source(p["source"].as_str().unwrap());
                        let bytes = payload(&p);
                        let ready = artifact(&bytes);
                        assert!(takes.insert(id, (attempt, mime, bytes, ready)).is_none());
                        response(id, attempt, "preparing", mime, None)
                    }
                    "keep_status" => {
                        let id = uuid(&p["id"]);
                        let (attempt, mime, _, ready) = &takes[&id];
                        response(id, *attempt, "ready", mime, Some(ready))
                    }
                    "keep_read" => {
                        let (attempt, _, bytes, ready) = &takes[&uuid(&p["id"])];
                        let offset = p["offset"].as_u64().unwrap();
                        let length = p["length"].as_u64().unwrap();
                        assert_eq!(uuid(&p["attempt"]), *attempt);
                        assert_eq!(p["hash"], ready.hash);
                        assert!((1..=CHUNK_BYTES).contains(&length));
                        request.reply.send(Ok(bytes[offset as usize..(offset + length) as usize].to_vec())).unwrap();
                        continue;
                    }
                    "keep_release" => {
                        let id = uuid(&p["id"]);
                        let (attempt, mime, bytes, ready) = takes.remove(&id).unwrap();
                        assert_eq!(uuid(&p["attempt"]), attempt);
                        assert_eq!(p["hash"], ready.hash);
                        let hash = kaijutsu_cas::ContentHash::from_str_checked(&ready.hash).unwrap();
                        assert_eq!(cas.retrieve(&hash).unwrap().unwrap(), bytes);
                        response(id, attempt, "released", mime, Some(&ready))
                    }
                    other => panic!("unexpected action {other}"),
                };
                answer(request, reply);
            }
        });
        (actions, task)
    }

    fn result_id(result: KjResult) -> Uuid {
        match result { KjResult::Ok { data: Some(data), .. } => uuid(&data["id"]), other => panic!("keep failed: {other:?}") }
    }

    async fn wait_phase(job: &Job, phase: &str) {
        let done = tokio::time::timeout(Duration::from_secs(8), async {
            while job.state.lock().phase != phase { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await;
        assert!(done.is_ok(), "expected {phase}: {}", job.view());
    }

    fn cas_object_count(d: &crate::kj::KjDispatcher) -> usize {
        fn files(dir: &std::path::Path) -> usize {
            let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
            entries.flatten().map(|e| if e.path().is_dir() { files(&e.path()) } else { 1 }).sum()
        }
        files(&d.kernel().cas().config().objects_dir())
    }

    fn snapshot_request(nodes: &[&str], sources: &[&str], into: Option<&str>, all: bool) -> SnapshotRequest {
        SnapshotRequest {
            nodes: nodes.iter().map(|s| s.to_string()).collect(), sources: sources.iter().map(|s| s.to_string()).collect(),
            last: Duration::from_secs(60), ago: Duration::ZERO, into: into.map(str::to_string), all,
        }
    }

    // Astra 2026-12-19: a snapshot never writes into another context.
    #[tokio::test]
    async fn a_snapshot_into_another_context_is_refused_before_any_node_or_cas_work() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let actions = recording_node(&d);
        let person = PrincipalId::new();
        let home = crate::kj::test_helpers::register_context(&d, Some("home"), None, person);
        let other = crate::kj::test_helpers::register_context(&d, Some("other"), None, person);
        for ctx in [home, other] {
            d.block_store().create_document(ctx, kaijutsu_types::DocKind::Conversation, None).expect("create_document");
        }
        let caller = crate::kj::test_helpers::caller_with_context(home);
        let cas_before = cas_object_count(&d);
        let blocks_before = d.blocks.block_snapshots(other).unwrap().len();
        for target in ["other".to_string(), other.to_string()] {
            let refused = d.audio_snapshot(snapshot_request(&["audio/test"], &[], Some(&target), false), &caller).await;
            assert!(!refused.is_ok(), "a cross-context --into must be refused ({target}): {refused:?}");
            assert!(refused.message().contains("--into"), "{}", refused.message());
        }
        assert!(actions.lock().is_empty(), "no node request before the refusal: {:?}", actions.lock());
        assert_eq!(cas_object_count(&d), cas_before, "nothing was stored in CAS");
        assert_eq!(d.blocks.block_snapshots(other).unwrap().len(), blocks_before, "the other context got no block");
    }

    #[tokio::test]
    async fn a_snapshot_into_the_callers_own_context_still_works() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let _actions = recording_node(&d);
        let person = PrincipalId::new();
        let home = crate::kj::test_helpers::register_context(&d, Some("home"), None, person);
        d.block_store().create_document(home, kaijutsu_types::DocKind::Conversation, None).expect("create_document");
        let caller = crate::kj::test_helpers::caller_with_context(home);
        for into in [".".to_string(), home.to_string()] {
            let taken = d.audio_snapshot(snapshot_request(&["audio/test"], &["36:0"], Some(&into), false), &caller).await;
            assert!(taken.is_ok(), "--into {into} names the caller's own context: {taken:?}");
        }
        let KjResult::Ok { data: Some(data), .. } = d.audio_snapshot(snapshot_request(&["audio/test"], &["36:0"], None, false), &caller).await else { panic!() };
        let blocks = d.blocks.block_snapshots(home).unwrap();
        assert!(blocks.iter().any(|b| b.content.contains(data["manifest"].as_str().unwrap())));
    }

    // Astra 2026-12-19: taking every source is deliberate (--all), not a default.
    #[tokio::test]
    async fn a_snapshot_with_no_selection_is_refused_before_any_node_request() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let actions = recording_node(&d);
        let person = PrincipalId::new();
        let home = crate::kj::test_helpers::register_context(&d, Some("home"), None, person);
        let caller = crate::kj::test_helpers::caller_with_context(home);
        let refused = d.audio_snapshot(snapshot_request(&[], &[], None, false), &caller).await;
        assert!(!refused.is_ok(), "a bare snapshot must be refused: {refused:?}");
        for flag in ["--node", "--source", "--all"] {
            assert!(refused.message().contains(flag), "the refusal names {flag}: {}", refused.message());
        }
        assert!(actions.lock().is_empty(), "no node request before the refusal: {:?}", actions.lock());
    }

    #[tokio::test]
    async fn a_snapshot_with_all_node_or_source_selection_is_accepted() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let actions = recording_node(&d);
        let person = PrincipalId::new();
        let home = crate::kj::test_helpers::register_context(&d, Some("home"), None, person);
        d.block_store().create_document(home, kaijutsu_types::DocKind::Conversation, None).expect("create_document");
        let caller = crate::kj::test_helpers::caller_with_context(home);
        for (label, request) in [
            ("--all", snapshot_request(&[], &["36:0"], None, true)),
            ("--node", snapshot_request(&["audio/test"], &["36:0"], None, false)),
            ("--source", snapshot_request(&[], &["36:0"], None, false)),
        ] {
            let taken = d.audio_snapshot(request, &caller).await;
            assert!(taken.is_ok(), "{label} selects a snapshot: {taken:?}");
        }
        assert!(actions.lock().iter().any(|a| a == "inventory"));
    }

    #[tokio::test]
    #[ignore = "caller authorization lands with lane A; see Astra 2026-12-19"]
    async fn keep_and_snapshot_refuse_a_house_seat_that_is_neither_owner_nor_performer() {
        use crate::mcp::{Capability, ContextToolBinding};
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let actions = recording_node(&d);
        let owner = PrincipalId::new();
        let stranger = PrincipalId::new();
        let ctx = crate::kj::test_helpers::register_context(&d, Some("shared"), None, owner);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        // Joined to the house context, but neither its owner nor its performer.
        let caller = crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(stranger, Some(ctx), kaijutsu_types::SessionId::new()).with_actor(stranger, None));
        let keep = d.audio_keep("audio/test".into(), "36:0".into(), Uuid::new_v4(), 1, &caller).await;
        let snapshot = d.audio_snapshot(snapshot_request(&["audio/test"], &[], None, false), &caller).await;
        assert!(!keep.is_ok() && !snapshot.is_ok(), "{keep:?} {snapshot:?}");
        assert!(actions.lock().is_empty(), "refused before any node request: {:?}", actions.lock());
    }

    #[test]
    fn pcm_sources_get_a_server_owned_wav_mime() {
        assert_eq!(mime_for_source("pcm:bluebox:0"), kaijutsu_audio::PCM_WAV_MIME);
        assert_eq!(mime_for_source("24:0"), kaijutsu_audio::MIDI_HISTORY_MIME);
        assert!(validate_mime(&json!({}), kaijutsu_audio::PCM_WAV_MIME).is_err());
        assert!(validate_mime(&json!({}), kaijutsu_audio::MIDI_HISTORY_MIME).is_err());
        assert!(validate_mime(&json!({"mime": kaijutsu_audio::MIDI_HISTORY_MIME}), kaijutsu_audio::PCM_WAV_MIME).is_err());
        assert!(validate_mime(&json!({"mime": kaijutsu_audio::PCM_WAV_MIME}), kaijutsu_audio::PCM_WAV_MIME).is_ok());
    }

    #[tokio::test]
    async fn ambiguous_keep_acks_retain_addressable_jobs() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        for refusal in [true, false] {
            let fixture = async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "inventory");
                answer(request, inventory_fixture());
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep");
                if refusal { request.reply.send(Err("keep refused for test".into())).unwrap(); }
                else { drop(request); }
            };
            let (kept, ()) = tokio::join!(d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller), fixture);
            let id = result_id(kept);
            let job = d.audio_keeps.get(id, owner).unwrap();
            let view = job.view();
            assert_eq!(view["state"], "reserving");
            assert_eq!(view["protection"], "unconfirmed");
            assert!(view["error"].is_string());
        }
        assert_eq!(d.audio_keeps.0.lock().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_ack_quarantines_reservation_before_polling() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        for mime in [None, Some(json!(kaijutsu_audio::PCM_WAV_MIME)), Some(json!(42))] {
            let fixture = async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "inventory");
                answer(request, inventory_fixture());
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep");
                let p = params(&request);
                let mut reply = response(uuid(&p["id"]), uuid(&p["attempt"]), "preparing", kaijutsu_audio::MIDI_HISTORY_MIME, None);
                if let Some(mime) = mime { reply["mime"] = mime; }
                else { reply.as_object_mut().unwrap().remove("mime"); }
                answer(request, reply);
            };
            let (kept, ()) = tokio::join!(d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller), fixture);
            let id = result_id(kept);
            let job = d.audio_keeps.get(id, owner).unwrap();
            assert!(job.state.lock().protocol_error);
            assert_eq!(job.view()["protection"], "unconfirmed");
            assert!(!d.audio_keep_retry(id, &caller).await.is_ok());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_reports_an_ambiguous_reservation_as_pending() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let context = crate::kj::test_helpers::register_context(&d, Some("home"), None, owner);
        d.blocks.create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let caller = crate::kj::test_helpers::caller_with_context(context);
        let daemon = tokio::spawn(async move {
            let mut id = None;
            while let Some(request) = receiver.recv().await {
                match request.action.as_str() {
                    "inventory" => answer(request, inventory_fixture()),
                    "keep" => { id = Some(uuid(&params(&request)["id"])); drop(request); }
                    "keep_status" => {
                        assert_eq!(Some(uuid(&params(&request)["id"])), id);
                        drop(request);
                    }
                    other => panic!("unexpected {other} during an ambiguous reservation"),
                }
            }
        });
        let kept = d.audio_snapshot(snapshot_request(&["audio/test"], &["36:0"], None, false), &caller).await;
        let KjResult::Ok { data: Some(value), .. } = kept else { panic!("snapshot lost its pending reservation: {kept:?}"); };
        assert_eq!(value["parts"], json!([]));
        assert_eq!(value["skipped"], json!([]));
        let pending = value["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["state"], "reserving");
        assert!(d.audio_keep_status(uuid(&pending[0]["job"]), &caller).is_ok());
        daemon.abort();
    }

    #[tokio::test]
    async fn midi_ack_retry_and_status_publish_and_release() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, vec![owner], "preparing");
        d.audio_keeps.insert(job.clone()).unwrap();
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let payload = br#"{"kind":"midi-history"}"#;
        let ready = artifact(payload);
        let hash = kaijutsu_cas::ContentHash::from_data(payload);
        let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
        let fixture = async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            answer(request, response(id, attempt, "ready", mime, Some(&ready)));
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_read");
            assert_eq!(uuid(&params(&request)["attempt"]), attempt);
            request.reply.send(Ok(vec![0; payload.len()])).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            answer(request, response(id, attempt, "ready", mime, Some(&ready)));
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_retry");
            let value = params(&request);
            assert_eq!(uuid(&value["previous_attempt"]), attempt);
            let next = uuid(&value["attempt"]);
            assert_ne!(next, attempt);
            drop(request); // Rotation succeeded, but its acknowledgement was lost.
            for _ in 0..2 {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status");
                answer(request, response(id, next, "ready", mime, Some(&ready)));
            }
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_read");
            assert_eq!(uuid(&params(&request)["attempt"]), next);
            request.reply.send(Ok(payload.to_vec())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            assert_eq!(uuid(&params(&request)["attempt"]), next);
            assert_eq!(d.kernel().cas().retrieve(&hash).unwrap().unwrap(), payload);
            answer(request, response(id, next, "released", mime, Some(&ready)));
        };
        let keep = async {
            assert!(advance(d.kernel(), &job).await.unwrap_err().contains("hash mismatch"));
            assert_eq!(job.state.lock().phase, "failed");
            assert!(!d.kernel().cas().exists(&hash));
            assert!(d.audio_keep_retry(id, &caller).await.is_ok());
            assert_eq!(job.state.lock().phase, "reserving");
            advance(d.kernel(), &job).await.unwrap();
            assert_eq!(job.state.lock().phase, "ready");
            advance(d.kernel(), &job).await.unwrap();
        };
        tokio::join!(keep, fixture);
        assert_eq!(job.state.lock().phase, "complete");
    }

    #[tokio::test]
    async fn stale_final_chunk_never_publishes_or_releases() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        let (replacement, mut next_receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, Vec::new(), "preparing");
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let payload = b"take";
        let ready = artifact(payload);
        let (error, ()) = tokio::join!(advance(d.kernel(), &job), async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            answer(request, response(id, attempt, "ready", kaijutsu_audio::MIDI_HISTORY_MIME, Some(&ready)));
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_read");
            attach_node(&d, "audio/test", "one", Some(replacement));
            request.reply.send(Ok(payload.to_vec())).unwrap();
        });
        assert!(error.unwrap_err().contains("attachment changed"));
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(payload)));
        assert!(receiver.try_recv().is_err() && next_receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn forged_status_or_retry_cannot_publish_or_release() {
        use kaijutsu_cas::ContentStore;
        for case in ["missing MIME", "wrong MIME", "malformed MIME", "wrong attempt", "changed hash", "claimed release", "retry MIME"] {
            let d = crate::kj::test_helpers::test_dispatcher().await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
            attach_node(&d, "audio/test", "one", Some(sender));
            let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, Vec::new(), "ready");
            let ready = artifact(b"take");
            let hash = kaijutsu_cas::ContentHash::from_data(b"take");
            job.state.lock().preflight = Some(ready.clone());
            let (id, attempt) = (job.id, job.state.lock().attempt);
            let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
            let next = Uuid::new_v4();
            if case == "retry MIME" { job.state.lock().retry = Some(next); }
            let (result, ()) = tokio::join!(advance(d.kernel(), &job), async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status");
                let mut value = response(id, attempt, "ready", mime, Some(&ready));
                match case {
                    "missing MIME" => { value.as_object_mut().unwrap().remove("mime"); }
                    "wrong MIME" => value["mime"] = json!(kaijutsu_audio::PCM_WAV_MIME),
                    "malformed MIME" => value["mime"] = json!(42),
                    "wrong attempt" => value["attempt"] = json!(next),
                    "changed hash" => value["hash"] = json!(artifact(b"fake").hash),
                    "claimed release" => value = response(id, attempt, "released", mime, Some(&ready)),
                    "retry MIME" => (),
                    _ => unreachable!(),
                }
                answer(request, value);
                if case == "retry MIME" {
                    let request = receiver.recv().await.unwrap();
                    assert_eq!(request.action, "keep_retry");
                    answer(request, response(id, next, "ready", kaijutsu_audio::PCM_WAV_MIME, Some(&ready)));
                }
            });
            assert!(result.is_err() && job.state.lock().protocol_error, "{case}");
            assert!(receiver.try_recv().is_err(), "{case} reached pull or release");
            assert!(!d.kernel().cas().exists(&hash), "{case} published");
        }
    }

    #[tokio::test]
    async fn cancellation_reconciles_after_protocol_error_and_lost_ack() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let principal = select_node(d.kernel(), "audio/test").unwrap().principal;
        let job = test_job(principal, vec![owner], "preparing");
        job.protocol_error("malformed keep acknowledgement".into());
        d.audio_keeps.insert(job.clone()).unwrap();
        for _ in 1..MAX_ACTIVE { d.audio_keeps.insert(test_job(principal, vec![], "ready")).unwrap(); }
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let fixture = async {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_cancel");
            drop(request);
            for state in ["cancelling", "cancelled"] {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status");
                assert_eq!(job.state.lock().phase, "cancelling");
                assert!(d.audio_keeps.insert(test_job(principal, vec![], "ready")).is_err());
                answer(request, response(id, attempt, state, kaijutsu_audio::MIDI_HISTORY_MIME, None));
            }
        };
        let cancel = async {
            assert!(d.audio_keep_cancel(id, &caller).await.is_ok());
            wait_phase(&job, "cancelled").await;
        };
        tokio::join!(cancel, fixture);
        assert!(d.audio_keeps.insert(test_job(principal, vec![], "ready")).is_ok());
        assert!(job.state.lock().hash.is_none());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn ambiguous_or_unexpected_cancel_status_quarantines_job() {
        for case in ["dropped", "different id", "different attempt", "wrong MIME", "still ready", "claimed release"] {
            let d = crate::kj::test_helpers::test_dispatcher().await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
            attach_node(&d, "audio/test", "one", Some(sender));
            let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, Vec::new(), "cancelling");
            let (id, attempt) = (job.id, job.state.lock().attempt);
            let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
            let (settled, ()) = tokio::join!(reconcile_cancel_once(d.kernel(), &job), async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status");
                let ready = artifact(b"take");
                let reply = match case {
                    "dropped" => { drop(request); return; }
                    "different id" => response(Uuid::new_v4(), attempt, "cancelled", mime, None),
                    "different attempt" => response(id, Uuid::new_v4(), "cancelled", mime, None),
                    "wrong MIME" => response(id, attempt, "cancelled", kaijutsu_audio::PCM_WAV_MIME, None),
                    "still ready" => response(id, attempt, "ready", mime, Some(&ready)),
                    "claimed release" => response(id, attempt, "released", mime, Some(&ready)),
                    _ => unreachable!(),
                };
                answer(request, reply);
            });
            assert!(settled.is_err(), "{case} incorrectly settled");
            assert_eq!(job.state.lock().phase, "cancelling");
            assert!(job.state.lock().hash.is_none());
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_polling_is_bounded_and_duplicate_cancel_rearms_once() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let owner = PrincipalId::new();
        let caller = caller_as(owner, owner);
        let job = test_job(select_node(d.kernel(), "audio/test").unwrap().principal, vec![owner], "preparing");
        d.audio_keeps.insert(job.clone()).unwrap();
        let (id, attempt) = (job.id, job.state.lock().attempt);
        let mime = kaijutsu_audio::MIDI_HISTORY_MIME;
        let daemon = tokio::spawn(async move {
            for _ in 0..2 {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_cancel");
                answer(request, response(id, attempt, "cancelling", mime, None));
            }
            for n in 0..=MAX_CANCEL_POLLS {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep_status", "cancellation may not retry or release");
                let phase = if n < MAX_CANCEL_POLLS { "cancelling" } else { "cancelled" };
                answer(request, response(id, attempt, phase, mime, None));
            }
            receiver
        });
        assert!(d.audio_keep_cancel(id, &caller).await.is_ok());
        assert!(d.audio_keep_cancel(id, &caller).await.is_ok());
        assert!(job.cancel_poller.lock().pending, "duplicate request must hand off, not run another poller");
        assert!(!d.audio_keep_retry(id, &caller).await.is_ok());
        wait_phase(&job, "cancelled").await;
        let mut receiver = daemon.await.unwrap();
        assert!(d.audio_keep_cancel(id, &caller).await.is_ok());
        assert!(receiver.try_recv().is_err());
    }

    // ── kj audio notes ──────────────────────────────────────────────────────

    const MS: u64 = 1_000_000;

    #[test]
    fn the_beat_grid_maps_kernel_time_both_ways_and_the_window_starts_on_a_bar() {
        // Beat 100 fell at t = 10 s; beats are 500 ms apart (120 BPM).
        let grid = BeatGrid { playhead: 100, anchor_ns: 10_000 * MS, period_ns: 500 * MS };
        assert_eq!(grid.beat_at(10_000 * MS), 100.0);
        assert_eq!(grid.beat_at(10_750 * MS), 101.5);
        assert_eq!(grid.beat_at(9_000 * MS), 98.0, "before the anchor maps to earlier beats");
        assert_eq!(grid.ns_at(98.0), 9_000 * MS);
        assert_eq!(grid.ns_at(grid.beat_at(10_333 * MS)), 10_333 * MS);
        // Now is 250 ms into beat 100. By default the window ends at the last
        // whole bar line at or before now (beat 100), never at the future.
        assert_eq!(notes_window(&grid, 10_250 * MS, 8, 4, None).unwrap(), (92, 100, 8));
        assert_eq!(notes_window(&grid, 10_250 * MS, 8, 4, Some(100)).unwrap(), (92, 100, 8));
        // An explicit end is the window's end exactly, with no bar re-alignment.
        assert_eq!(notes_window(&grid, 10_250 * MS, 8, 4, Some(99)).unwrap(), (91, 99, 8));
        assert_eq!(notes_window(&grid, 10_250 * MS, 6, 4, Some(98)).unwrap(), (92, 98, 6));
        // Mid-bar (beat 103.5) the default still ends on the bar line, beat 100.
        assert_eq!(notes_window(&grid, 10_000 * MS + 1_750 * MS, 4, 4, None).unwrap(), (96, 100, 4));
        // 3/4 meter: the last bar line at or before beat 100.5 is beat 99.
        assert_eq!(notes_window(&grid, 10_250 * MS, 4, 3, None).unwrap(), (95, 99, 4));
        // The future is refused, naming how far.
        let future = notes_window(&grid, 10_250 * MS, 8, 4, Some(101)).unwrap_err();
        assert!(future.contains("beat 101") && future.contains("100.5"), "{future}");
    }

    #[test]
    fn a_midi_source_matches_by_address_or_name_and_a_miss_lists_the_choices() {
        let inventory = inventory_fixture();
        assert_eq!(match_midi_source(&inventory, "36:0").unwrap(), "36:0");
        assert_eq!(match_midi_source(&inventory, "keystep").unwrap(), "36:0");
        let missing = match_midi_source(&inventory, "jdxi").unwrap_err();
        assert!(missing.contains("no listening MIDI source matches 'jdxi'") && missing.contains("36:0 (KeyStep Pro"), "{missing}");
        let mut two = inventory_fixture();
        two["ports"] = json!([{"address": "36:0", "client_name": "KeyStep Pro"}, {"address": "32:0", "client_name": "KeyStep 37"}]);
        let ambiguous = match_midi_source(&two, "keystep").unwrap_err();
        assert!(ambiguous.contains("matches 2 MIDI ports") && ambiguous.contains("32:0 (KeyStep 37") && ambiguous.contains("36:0 (KeyStep Pro"), "{ambiguous}");
        assert!(match_midi_source(&inventory, "").is_err(), "an empty name matches nothing");
    }

    fn serve_track(d: &crate::kj::KjDispatcher, playing: bool, anchor_ns: u64) {
        use crate::hyoushigi::{BeatRequest, TrackSnapshot};
        let (tx, mut rx) = crate::hyoushigi::BeatIngress::with_capacity(64);
        d.kernel().set_beat_ingress(tx);
        let snapshot = TrackSnapshot {
            id: kaijutsu_types::TrackId::new("jam").unwrap(), score_context: kaijutsu_types::ContextId::new(), playing,
            playhead: 100, period: Duration::from_millis(500), beats_per_phrase: 16, beat_count: 100,
            last_epoch_ns: anchor_ns, clock_kind: "modeled".into(), attached: vec![],
        };
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                if let BeatRequest::Snapshot { reply } = request { let _ = reply.send(vec![snapshot.clone()]); }
            }
        });
    }

    fn notes_request(source: &str) -> NotesRequest {
        NotesRequest { node: "audio/test".into(), source: source.into(), track: "jam".into(), beats: 8, bar_beats: 4, lookback_beats: None, end_beat: None }
    }

    #[tokio::test]
    async fn notes_asks_the_node_for_the_bar_aligned_window_and_returns_text_without_writing_cas() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let anchor = epoch_now_ns() - 250 * MS;
        serve_track(&d, true, anchor);
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let windows = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = windows.clone();
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let params: Value = serde_json::from_slice(&request.params).unwrap();
                let reply = match request.action.as_str() {
                    "inventory" => inventory_fixture(),
                    "midi_window" => {
                        seen.lock().push(params);
                        json!({"source": "36:0", "generation": "00000000-0000-0000-0000-000000000036", "lost": 2,
                            "events": [
                                {"epoch_ns": anchor - 5_000 * MS, "bytes": [0x90, 55, 80]},
                                {"epoch_ns": anchor - 1_000 * MS, "bytes": [0x90, 60, 100]},
                                {"epoch_ns": anchor - 900 * MS, "bytes": [0x80, 60, 0]},
                                {"epoch_ns": anchor, "bytes": [0x90, 64, 90]}]})
                    }
                    other => panic!("unexpected action {other}"),
                };
                let _ = request.reply.send(Ok(serde_json::to_vec(&reply).unwrap()));
            }
        });
        let result = d.audio_notes(notes_request("keystep")).await;
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("notes failed: {result:?}") };
        // Beat 100 fell 250 ms ago, so now is beat 100.5. The window ends on the
        // bar line at beat 100 (the anchor), and 8 beats back is beat 92, 4 s
        // before it.
        let asked = windows.lock().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0]["source"], "36:0", "the name resolved to the inventory's address");
        // The request reaches two bars (8 beats, 4 s) before the window start.
        assert_eq!(asked[0]["start_ns"].as_u64().unwrap(), anchor - 8_000 * MS);
        assert_eq!(data["lookback_beats"], 8);
        assert_eq!(data["start_ns"].as_u64().unwrap(), anchor - 4_000 * MS, "the reported window is the true one");
        assert_eq!(asked[0]["end_ns"].as_u64().unwrap(), anchor, "the window ends at the phrase, not at wall-clock now");
        assert_eq!(asked[0]["kinds"], json!([8, 9, 11]), "only notes and controllers are asked for");
        assert_eq!((data["start_beat"].as_i64(), data["end_beat"].as_i64(), data["beats"].as_u64(), data["clock"].as_str()), (Some(92), Some(100), Some(8), Some("modeled")));
        assert_eq!(data["partial"], false);
        // Plumbing, not the transcriber's output: every event was passed and the
        // text is the ABC then the feel line.
        assert_eq!((data["events"].as_u64(), data["lost"].as_u64()), (Some(4), Some(2)),
            "all four events reach the converter, the one before the window included");
        assert_eq!(result.message(), format!("{}\n{}", data["abc"].as_str().unwrap().trim_end(), data["feel"].as_str().unwrap()));
        for text in [data["abc"].as_str().unwrap(), result.message()] {
            assert!(!kaijutsu_cas::ContentStore::exists(d.kernel().cas().as_ref(), &kaijutsu_cas::ContentHash::from_data(text.as_bytes())), "notes writes nothing to CAS");
        }
    }

    #[tokio::test]
    async fn notes_fails_fast_and_says_why_for_a_missing_node_an_old_node_and_a_bad_track_or_source() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        serve_track(&d, true, epoch_now_ns());
        let missing = d.audio_notes(notes_request("keystep")).await;
        assert!(missing.message().contains("kj audio notes") && missing.message().contains("0 connected instances"), "{}", missing.message());

        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let reply = match request.action.as_str() {
                    "inventory" => Ok(serde_json::to_vec(&inventory_fixture()).unwrap()),
                    other => Err(format!("unknown audio peer action '{other}'; use status, inventory, keep or keep_status")),
                };
                let _ = request.reply.send(reply);
            }
        });
        let old = d.audio_notes(notes_request("keystep")).await;
        assert!(old.message().contains("too old") && old.message().contains("midi_window"), "{}", old.message());
        let nothing = d.audio_notes(notes_request("jdxi")).await;
        assert!(nothing.message().contains("no listening MIDI source matches 'jdxi'") && nothing.message().contains("36:0"), "{}", nothing.message());
        let mut ghost = notes_request("keystep");
        ghost.track = "ghost".into();
        let unknown = d.audio_notes(ghost).await;
        assert!(unknown.message().contains("unknown track 'ghost'") && unknown.message().contains("jam"), "{}", unknown.message());
    }

    #[tokio::test]
    async fn notes_refuses_a_stopped_track() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        serve_track(&d, false, epoch_now_ns());
        let stopped = d.audio_notes(notes_request("keystep")).await;
        assert!(stopped.message().contains("is not playing"), "{}", stopped.message());
    }

    #[tokio::test]
    async fn notes_gives_up_on_a_silent_node_within_its_wait() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        serve_track(&d, true, epoch_now_ns());
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        // The node takes requests and never answers.
        let held = tokio::spawn(async move { let mut held = Vec::new(); while let Some(r) = receiver.recv().await { held.push(r); } });
        let started = std::time::Instant::now();
        let silent = d.audio_notes(notes_request("keystep")).await;
        held.abort();
        assert!(silent.message().contains("did not answer") || silent.message().contains("no answer"), "{}", silent.message());
        assert!(started.elapsed() < Duration::from_secs(3), "waited {:?}", started.elapsed());
    }

    /// A fake node that answers the inventory with `covered` seconds of
    /// coverage for 36:0 and records each `midi_window` request.
    fn covered_node(d: &crate::kj::KjDispatcher, covered: f64) -> Arc<Mutex<Vec<Value>>> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(d, "audio/test", "one", Some(sender));
        let windows = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = windows.clone();
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let params: Value = serde_json::from_slice(&request.params).unwrap();
                let reply = match request.action.as_str() {
                    "inventory" => { let mut inv = inventory_fixture(); inv["sources"][0]["covered_seconds"] = json!(covered); inv }
                    "midi_window" => { seen.lock().push(params); json!({"events": [], "lost": 0}) }
                    other => panic!("unexpected action {other}"),
                };
                let _ = request.reply.send(Ok(serde_json::to_vec(&reply).unwrap()));
            }
        });
        windows
    }

    #[tokio::test]
    async fn notes_clamps_its_lookback_to_what_the_node_still_holds() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let anchor = epoch_now_ns() - 250 * MS;
        serve_track(&d, true, anchor);
        // The window starts 4 s before the anchor; its lookback would reach 8 s
        // back. The node holds 6 s (from 5.75 s before the anchor, less the edge
        // margin), so the lookback is cut and the window itself is whole.
        let windows = covered_node(&d, 6.0);
        let result = d.audio_notes(notes_request("keystep")).await;
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("notes failed: {result:?}") };
        let asked = windows.lock().clone();
        let fetched = asked[0]["start_ns"].as_u64().unwrap();
        assert!(fetched.abs_diff(anchor - 5_250 * MS) < 300 * MS, "fetch started {} ms before the anchor", (anchor - fetched) / MS);
        assert_eq!(data["partial"], false);
        assert!(!result.message().contains("partial"), "{}", result.message());
    }

    #[tokio::test]
    async fn notes_marks_a_window_the_node_only_partly_holds_instead_of_failing() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let anchor = epoch_now_ns() - 250 * MS;
        serve_track(&d, true, anchor);
        // The node holds 2 s: coverage begins about 1.75 s before the anchor, after
        // the window's start at 4 s before it.
        let windows = covered_node(&d, 2.0);
        let result = d.audio_notes(notes_request("keystep")).await;
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("notes failed: {result:?}") };
        let asked = windows.lock().clone();
        assert!(asked[0]["start_ns"].as_u64().unwrap().abs_diff(anchor - 1_250 * MS) < 800 * MS, "{asked:?}");
        assert_eq!(data["partial"], true);
        assert!(data["covered_start_ns"].as_u64().unwrap() > anchor - 4_000 * MS);
        assert_eq!(data["start_beat"], 92, "the window itself stays the true one");
        assert!(result.message().contains("partial"), "{}", result.message());
        // A node that holds nothing before the window's end has nothing to read.
        let d = crate::kj::test_helpers::test_dispatcher().await;
        serve_track(&d, true, epoch_now_ns() - 250 * MS);
        covered_node(&d, 0.2);
        let nothing = d.audio_notes(notes_request("keystep")).await;
        assert!(nothing.message().contains("only for the last 0.2 s"), "{}", nothing.message());
    }

    #[tokio::test]
    async fn notes_refuses_an_end_beat_in_the_future_and_ends_exactly_at_an_explicit_one() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let anchor = epoch_now_ns() - 250 * MS;
        serve_track(&d, true, anchor);
        let windows = covered_node(&d, 600.0);
        let mut request = notes_request("keystep");
        request.end_beat = Some(96);
        let result = d.audio_notes(request).await;
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("notes failed: {result:?}") };
        let asked = windows.lock().clone();
        assert_eq!(asked[0]["end_ns"].as_u64().unwrap(), anchor - 2_000 * MS);
        assert_eq!((data["start_beat"].as_i64(), data["end_beat"].as_i64()), (Some(88), Some(96)));
        let mut future = notes_request("keystep");
        future.end_beat = Some(104);
        let refused = d.audio_notes(future).await;
        assert!(refused.message().contains("beat 104") && refused.message().contains("future"), "{}", refused.message());
        assert_eq!(windows.lock().len(), 1, "a refused end asks the node nothing");
    }
}
