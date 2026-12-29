//! Bounded retained-take publication jobs. Hardware remains owned by peers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;
use kaijutsu_types::PrincipalId;
use crate::{Kernel, audio_nodes::{AUDIO_ACTIONS, AudioRequest}, vfs::VfsOps};
use super::{KjCaller, KjDispatcher, KjResult};

/// Active and remembered keep jobs. A snapshot of 5 min of one 48 kHz
/// stereo input is about 8 PCM parts plus one per MIDI source.
const MAX_ACTIVE: usize = 48;
const MAX_JOBS: usize = 128;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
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
    /// The actor and requester of the `kj audio keep` that started the job,
    /// frozen then. Only a caller whose actor is one of them reads or
    /// controls it; an empty set answers nobody.
    owners: Vec<PrincipalId>,
    path: Mutex<PathBuf>,
    retired_paths: Mutex<Vec<PathBuf>>,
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
}

fn terminal(phase: &str) -> bool { matches!(phase, "complete" | "cancelled") }

impl Job {
    fn view(&self) -> Value {
        let state = self.state.lock();
        json!({"id": self.id, "node": self.node, "instance": self.instance,
            "state": state.phase, "bytes": state.bytes, "hash": state.hash, "mime": state.mime,
            "error": state.error, "protection": if state.hash.is_some() { "kernel-cas" } else if state.phase == "reserving" { "unconfirmed" } else if state.phase == "cancelled" { "none" } else { "daemon-ram" }})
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
        if jobs.values().filter(|j| !terminal(j.state.lock().phase)).count() >= MAX_ACTIVE {
            return Err(format!("audio keep has {MAX_ACTIVE} active jobs; finish or cancel one first"));
        }
        if jobs.len() >= MAX_JOBS {
            let old = jobs.iter().find(|(_, j)| terminal(j.state.lock().phase)).map(|(id, _)| *id)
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

async fn select_instance(kernel: &Kernel, node: &str) -> Result<String, String> {
    let nodes = kernel.audio_nodes().read().instances_of(node);
    if nodes.len() == 1 { return Ok(nodes[0].instance.clone()); }
    Err(format!("'{node}' has {} connected instances; exactly one is required", nodes.len()))
}

async fn invoke(kernel: &Kernel, node: &str, instance: &str, action: &str, params: Value) -> Result<Value, String> {
    invoke_within(kernel, node, instance, action, params, kaijutsu_types::timeout::audio_node::KERNEL_WAIT, "audio peer timed out; keep acknowledgement may be pending").await
}

/// [`invoke`] with its own wait, for a read a caller cannot stall on. A reply
/// that arrives after `wait` finds its receiver gone and is dropped.
async fn invoke_within(kernel: &Kernel, node: &str, instance: &str, action: &str, params: Value, wait: Duration, timed_out: &str) -> Result<Value, String> {
    if !AUDIO_ACTIONS.contains(&action) { return Err(format!("'{action}' is not an audio node action")); }
    let (sender, principal) = kernel.audio_nodes().read().sender_for(node, instance)
        .ok_or_else(|| format!("audio instance '{instance}' of '{node}' is disconnected; protected material has not been released"))?;
    // The attach checked this; a retired or renamed character stops answering.
    match kernel.kernel_db().lock().get_character(principal) {
        Ok(Some(row)) if row.retired_at.is_none() && row.name == node => {}
        _ => return Err(format!("audio instance '{instance}' is not held by the live character '{node}'")),
    }
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let request = AudioRequest { action: action.into(), params: serde_json::to_vec(&params).map_err(|e| e.to_string())?, reply };
    let response = tokio::time::timeout(wait, async {
        sender.send(request).await.map_err(|_| "audio peer disconnected".to_string())?;
        receiver.await.map_err(|_| "audio peer dropped reply".to_string())
    }).await.map_err(|_| timed_out.to_string())??;
    let bytes = response.map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid audio peer reply: {e}"))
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

fn reported_path(job: &Job, status: &Value) -> Result<PathBuf, String> {
    let path = PathBuf::from(status["upload_path"].as_str().ok_or("audio keep status has no upload path")?);
    if *job.path.lock() != path && !job.retired_paths.lock().contains(&path) {
        return Err("audio keep status names an upload path not owned by this job".into());
    }
    Ok(path)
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
/// How long a snapshot waits for its uploads before reporting them pending.
const SNAPSHOT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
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
        text.push_str(&format!("- still uploading {} {}: kj audio keep-status {}\n",
            part["node"].as_str().unwrap_or("?"), part["source"].as_str().unwrap_or("?"), part["job"].as_str().unwrap_or("?")));
    }
    for skipped in manifest["skipped"].as_array().into_iter().flatten() {
        text.push_str(&format!("- skipped {} {}: {}\n", skipped["node"].as_str().unwrap_or("?"),
            skipped["source"].as_str().unwrap_or(""), skipped["reason"].as_str().unwrap_or("?")));
    }
    text
}

async fn new_staging(kernel: &Kernel) -> Result<PathBuf, String> {
    let mapped = kernel.vfs().real_path(Path::new("/tmp")).await.map_err(|e| e.to_string())?;
    if mapped.as_deref() != Some(Path::new("/tmp")) { return Err("audio keep requires VFS /tmp mapped to host /tmp".into()); }
    let dir = PathBuf::from(format!("/tmp/kaijutsu-audio-{}", Uuid::new_v4()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)] { use std::os::unix::fs::DirBuilderExt; builder.mode(0o700); }
    builder.create(&dir).map_err(|e| format!("cannot create audio upload staging: {e}"))?;
    let path = dir.join("capture.json");
    match kernel.vfs().real_path(&dir).await {
        Ok(Some(mapped)) if mapped == dir && kernel.vfs().resolve_real_path_sync(&path).as_ref() == Some(&path) => Ok(path),
        other => {
            std::fs::remove_dir(&dir).map_err(|e| format!("staging mapping failed and cleanup failed: {e}"))?;
            Err(format!("audio upload staging does not map to its host path: {other:?}"))
        }
    }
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
        match self.start_keep(node, source, generation, seconds, None, owners_of(caller)).await {
            Ok(job) => result(job.view()),
            Err(e) => KjResult::Err(e),
        }
    }

    /// Start one keep job: stage, reserve a slot, ask the node to protect the
    /// window, then leave `run_job` to accept the upload into CAS and release.
    /// `Ok` once the node acknowledged protection.
    async fn start_keep(&self, node: String, source: String, generation: Uuid, seconds: u32, window: Option<KeepWindow>, owners: Vec<PrincipalId>) -> Result<Arc<Job>, String> {
        let prepared = async {
            let instance = select_instance(self.kernel(), &node).await?;
            let id = Uuid::new_v4();
            let path = new_staging(self.kernel()).await?;
            let job = Arc::new(Job { id, node, instance, owners, path: Mutex::new(path), retired_paths: Mutex::new(Vec::new()), state: Mutex::new(State {
                phase: "reserving", bytes: 0, hash: None, error: None, mime: Some(mime_for_source(&source)), protocol_error: false,
            }), operation: tokio::sync::Mutex::new(()), cancel_poller: Mutex::new(CancelPollerState::default()) });
            if let Err(e) = self.audio_keeps.insert(job.clone()) { cleanup(&job.path.lock())?; return Err(e); }
            Ok(job)
        }.await;
        let job = prepared?;
        let mut params = json!({"id":job.id,"source":source,"generation":generation,"seconds":seconds,"upload_path":*job.path.lock()});
        if let Some(window) = window {
            params["window"] = json!({"start_epoch_ns": window.start_epoch_ns, "end_epoch_ns": window.end_epoch_ns});
        }
        let acknowledgement = invoke(self.kernel(), &job.node, &job.instance, "keep", params).await;
        // A peer error string can be an application refusal or a transport /
        // timeout / decode failure on the RPC bridge. Preserve the reserved
        // staging path and job for reconciliation; only a later status query
        // or explicit cancellation may retire it.
        match acknowledgement {
            Ok(value) => match expected_mime(&job)
                .and_then(|expected| validate_reply(&value, job.id, expected))
            {
                Ok(bytes) if value["state"] == "uploading" => {
                    let mut state = job.state.lock();
                    state.phase = "uploading";
                    state.bytes = bytes;
                }
                Ok(_) => job.protocol_error(format!("keep was not acknowledged: {value}")),
                Err(e) => job.protocol_error(e),
            },
            // Transport/peer errors remain ambiguous: preserve staging for
            // status reconciliation or explicit cancellation.
            Err(e) => job.error(e),
        }
        let kernel = self.kernel().clone();
        let worker = job.clone();
        tokio::spawn(async move { run_job(kernel, worker).await; });
        if job.state.lock().phase == "reserving" {
            return Err(format!("keep {} has no confirmed protection acknowledgement; inspect with kj audio keep-status {}: {}", job.id, job.id, job.state.lock().error.as_deref().unwrap_or("unknown reply")));
        }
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
            let inventory = match async {
                let instance = select_instance(self.kernel(), node).await?;
                invoke(self.kernel(), node, &instance, "inventory", json!({})).await
            }.await {
                Ok(value) => value,
                Err(e) => { skipped.push(json!({"node": node, "reason": e})); continue; }
            };
            for candidate in snapshot_candidates(&inventory) {
                if !request.sources.is_empty() && !request.sources.iter().any(|s| s == &candidate.source) { continue; }
                match plan_parts(&candidate, start_ns, end_ns, now_ns) {
                    Ok(parts) => plan.extend(parts.into_iter().map(|window| (node.clone(), candidate.clone(), window))),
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
        // history moves on; then wait for the uploads to land in CAS.
        let owners = owners_of(caller);
        let started = futures::future::join_all(plan.iter().map(|(node, candidate, window)| {
            let seconds = (window.end_epoch_ns - window.start_epoch_ns).div_ceil(1_000_000_000).max(1) as u32;
            self.start_keep(node.clone(), candidate.source.clone(), candidate.generation, seconds, Some(*window), owners.clone())
        })).await;
        let deadline = std::time::Instant::now() + SNAPSHOT_UPLOAD_TIMEOUT;
        let mut parts = Vec::new();
        let mut pending = Vec::new();
        for ((node, candidate, window), started) in plan.into_iter().zip(started) {
            let entry = json!({"node": node, "source": candidate.source, "label": candidate.label, "generation": candidate.generation,
                "start_epoch_ns": window.start_epoch_ns, "end_epoch_ns": window.end_epoch_ns});
            let job = match started {
                Ok(job) => job,
                Err(e) => { skipped.push(json!({"node": node, "source": candidate.source, "reason": e})); continue; }
            };
            enum Outcome { Kept(String), Failed(String), Pending(&'static str) }
            let outcome = loop {
                let (phase, hash, error) = { let s = job.state.lock(); (s.phase, s.hash.clone(), s.error.clone()) };
                if phase == "complete" { break Outcome::Kept(hash.unwrap_or_default()); }
                if matches!(phase, "failed" | "cancelled") || job.state.lock().protocol_error {
                    break Outcome::Failed(error.unwrap_or_else(|| phase.to_string()));
                }
                if std::time::Instant::now() >= deadline { break Outcome::Pending(phase); }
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
                    // Release what the node still holds for it; a failed
                    // part would otherwise keep its RAM and its job slot.
                    let _ = self.audio_keep_cancel(job.id, caller).await;
                    entry["reason"] = reason.into();
                    skipped.push(entry);
                }
                Outcome::Pending(phase) => {
                    // Still uploading: it lands in CAS when done. Name the job
                    // so it can be found with keep-status.
                    entry["job"] = job.id.to_string().into();
                    entry["state"] = phase.into();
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
        if job.state.lock().protocol_error {
            return KjResult::Err("audio keep reply failed MIME/protocol validation; retry refused".into());
        }
        if job.state.lock().phase != "failed" { return KjResult::Err("only a failed upload can be retried; inspect keep-status first".into()); }
        if let Err(e) = cleanup_job(&job) { return KjResult::Err(e); }
        job.retired_paths.lock().clear();
        let prepared = new_staging(self.kernel()).await;
        let path = match prepared { Ok(path) => path, Err(e) => return KjResult::Err(e) };
        // Remember the target before invoking: the upload may start even when
        // its acknowledgement is lost. Never delete a possibly live target.
        let previous = std::mem::replace(&mut *job.path.lock(), path.clone());
        job.retired_paths.lock().push(previous);
        job.state.lock().phase = "reserving";
        let expected = expected_mime(&job);
        match invoke(self.kernel(), &job.node, &job.instance, "keep_retry", json!({"id":id,"upload_path":path})).await {
            Ok(value) => match expected.and_then(|expected| validate_reply(&value, id, expected)) {
                Ok(bytes) if value["state"] == "uploading" => {
                    let mut state = job.state.lock();
                    state.phase = "uploading"; state.bytes = bytes; state.error = None;
                }
                Ok(_) => job.protocol_error("daemon did not acknowledge retry".into()),
                Err(e) => job.protocol_error(e),
            },
            Err(e) => job.error(e),
        }
        result(job.view())
    }

    pub(super) async fn audio_keep_cancel(&self, id: Uuid, caller: &KjCaller) -> KjResult {
        let job = match self.audio_keeps.get(id, caller.inv.actor_id) { Ok(job) => job, Err(e) => return KjResult::Err(e) };
        let _operation = job.operation.lock().await;
        if terminal(job.state.lock().phase) { return result(job.view()); }
        let expected = expected_mime(&job);
        match invoke(self.kernel(), &job.node, &job.instance, "keep_cancel", json!({"id":id})).await {
            Ok(value) => {
                if value["id"].as_str() != Some(id.to_string().as_str()) {
                    job.error("audio cancel replied with a different keep id".into());
                    return result(job.view());
                }
                // A daemon that no longer knows the id answers `cancelled`
                // with nothing protected and no MIME (it cannot know the
                // source); nothing can be published from that, so accept it.
                let nothing_held = value["state"] == "cancelled" && value["protection"] == "none" && value.get("mime").is_none();
                if let Err(error) = expected.and_then(|expected| if nothing_held { Ok(()) } else { validate_mime(&value, expected) }) {
                    job.error(error);
                    return result(job.view());
                }
                match value["state"].as_str() {
                    Some("cancelling") => {
                        job.state.lock().phase = "cancelling";
                        request_cancel_reconciler(self.kernel().clone(), job.clone());
                        return result(job.view());
                    }
                    Some("cancelled") => {
                        if let Err(e) = cleanup_job(&job) { job.error(e); return result(job.view()); }
                        let mut state = job.state.lock();
                        state.phase = "cancelled";
                        state.hash = None;
                        state.error = None;
                    }
                    _ => {
                        job.error("daemon did not acknowledge cancellation".into());
                        return result(job.view());
                    }
                }
            }
            Err(e) => job.error(e),
        }
        result(job.view())
    }
}

fn cleanup(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) { Ok(()) => {}, Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}, Err(e) => return Err(e.to_string()) }
    match std::fs::remove_dir(path.parent().ok_or("audio staging has no parent")?) {
        Ok(()) => Ok(()), Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()), Err(e) => Err(e.to_string()),
    }
}

fn cleanup_job(job: &Job) -> Result<(), String> {
    cleanup(&job.path.lock())?;
    for path in job.retired_paths.lock().iter() { cleanup(path)?; }
    Ok(())
}

/// Poll only for cancellation settlement and staging cleanup. Never accepts
/// CAS publication or invokes keep_release/keep_retry. Matching id and
/// server-owned MIME are required; unexpected or ambiguous replies preserve
/// quarantine instead of deleting staging.
async fn reconcile_cancel_once(kernel: &Arc<Kernel>, job: &Arc<Job>) -> Result<bool, String> {
    let status = invoke(kernel, &job.node, &job.instance, "keep_status", json!({"id":job.id})).await?;
    if status.get("id").and_then(Value::as_str) != Some(job.id.to_string().as_str()) {
        return Err("audio keep status replied with a different keep id during cancellation".into());
    }
    let expected = expected_mime(job)?;
    validate_mime(&status, expected)?;
    match status["state"].as_str() {
        Some("cancelling") => Ok(false),
        Some("cancelled") => {
            cleanup_job(job)?;
            let mut state = job.state.lock();
            state.phase = "cancelled";
            state.hash = None;
            state.error = None;
            Ok(true)
        }
        Some(other) => Err(format!(
            "unexpected audio keep status '{other}' during cancellation; staging retained"
        )),
        None => Err("audio keep status has no state during cancellation".into()),
    }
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
        job.error("cancel reconciliation timed out; staging and job quarantined".into());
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

async fn run_job(kernel: Arc<Kernel>, job: Arc<Job>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _operation = job.operation.lock().await;
        let phase = job.state.lock().phase;
        if terminal(phase) || job.state.lock().protocol_error || phase == "cancelling" { return; }
        if let Err(e) = advance(&kernel, &job).await { job.error(e); }
    }
}

async fn advance(kernel: &Arc<Kernel>, job: &Arc<Job>) -> Result<(), String> {
    if terminal(job.state.lock().phase) { return Ok(()); }
    if job.state.lock().phase == "cancelling" { return Ok(()); }
    if job.state.lock().protocol_error {
        return Err("audio keep reply failed MIME/protocol validation; publication refused".into());
    }
    if job.state.lock().hash.is_none() {
        let status = invoke(kernel, &job.node, &job.instance, "keep_status", json!({"id":job.id})).await?;
        let expected = expected_mime(job)?;
        let bytes = validate_reply(&status, job.id, expected).map_err(|error| {
            job.protocol_error(error.clone());
            error
        })?;
        let upload_path = reported_path(job, &status)?;
        match status["state"].as_str() {
            Some("cancelling") => {
                job.state.lock().phase = "cancelling";
                request_cancel_reconciler(kernel.clone(), job.clone());
                return Ok(());
            }
            Some("cancelled") => { cleanup_job(job)?; let mut state = job.state.lock(); state.phase = "cancelled"; state.hash = None; state.error = None; return Ok(()); }
            Some("preparing") => { job.state.lock().phase = "reserving"; return Ok(()); }
            Some("uploading") => { let mut state = job.state.lock(); state.phase = "uploading"; state.bytes = bytes; state.error = None; return Ok(()); }
            Some("failed") => { job.state.lock().phase = "failed"; return Err(status["error"].as_str().unwrap_or("daemon upload failed; material remains protected").into()); }
            Some("uploaded") => {},
            _ => return Err(format!("unknown audio keep state: {status}")),
        }
        let expected = status["hash"].as_str().ok_or("uploaded take has no hash")?.to_string();
        kaijutsu_cas::ContentHash::from_str_checked(&expected).map_err(|e| e.to_string())?;
        let cas = kernel.cas().clone();
        let path = upload_path;
        job.state.lock().phase = "accepting";
        let mime = expected_mime(job)?;
        let hash = tokio::task::spawn_blocking(move || accept_file(&cas, &path, bytes, &expected, mime)).await.map_err(|e| e.to_string())??;
        let mut state = job.state.lock(); state.hash = Some(hash); state.bytes = bytes; state.phase = "releasing"; state.error = None;
    }
    let hash = job.state.lock().hash.clone().expect("accepted hash");
    let reply = invoke(kernel, &job.node, &job.instance, "keep_release", json!({"id":job.id,"hash":hash})).await?;
    if reply["id"].as_str() != Some(job.id.to_string().as_str()) { return Err("audio release replied with a different keep id".into()); }
    if reply["state"] != "released" { return Err("daemon did not acknowledge release".into()); }
    cleanup_job(job)?;
    let mut state = job.state.lock(); state.phase = "complete"; state.error = None;
    Ok(())
}

fn accept_file(cas: &kaijutsu_cas::FileStore, path: &Path, bytes: u64, expected: &str, mime: &str) -> Result<String, String> {
    use kaijutsu_cas::ContentStore;
    use std::io::Read;
    if !ALLOWED_MIMES.contains(&mime) { return Err(format!("audio upload MIME '{mime}' is not allowed")); }
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.file_type().is_file() || metadata.len() != bytes || bytes > MAX_BYTES { return Err("audio upload is not a regular file with the reported bounded length".into()); }
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    // Read the bounded upload once, verify its length and hash, and only then
    // place the verified bytes in CAS. A mismatch never publishes an object.
    let mut data = Vec::with_capacity(bytes as usize);
    let mut buffer = [0u8; 65536];
    let mut count = 0u64;
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        count += n as u64;
        if count > bytes { return Err("audio upload changed length during acceptance".into()); }
        data.extend_from_slice(&buffer[..n]);
    }
    if count != bytes { return Err("audio upload is incomplete".into()); }
    let actual = kaijutsu_cas::ContentHash::from_data(&data);
    if actual.as_str() != expected { return Err("audio upload hash mismatch; protected take was not released".into()); }
    if mime == kaijutsu_audio::PCM_WAV_MIME {
        // The hash proves the bytes arrived intact, not that they are a PCM
        // take: check the WAV structure and its KJPC manifest before CAS.
        let parsed = kaijutsu_audio::parse_pcm_wav(&data).map_err(|e| format!("audio upload is not a PCM WAV: {e}"))?;
        let manifest: Value = parsed.manifest.as_deref().map(serde_json::from_slice).transpose()
            .map_err(|e| format!("audio upload's KJPC manifest is not JSON: {e}"))?
            .ok_or("audio upload has no KJPC manifest")?;
        if manifest["kind"] != "pcm-wav" { return Err("audio upload's manifest is not a pcm-wav take".into()); }
    }
    let stored = cas.store(&data, mime).map_err(|e| e.to_string())?;
    if stored.as_str() != expected { return Err("audio upload hash changed during acceptance".into()); }
    Ok(stored.to_string())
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
    async fn staging_requires_real_tmp_and_uses_private_unique_directories() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        assert!(new_staging(d.kernel()).await.is_err());
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let first = new_staging(d.kernel()).await.unwrap();
        let second = new_staging(d.kernel()).await.unwrap();
        assert_ne!(first, second);
        assert!(!first.exists(), "uploader exclusively creates its file");
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(first.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        cleanup(&first).unwrap();
        cleanup(&second).unwrap();
    }

    #[tokio::test]
    async fn publication_precedes_release_and_repeated_step_is_safe() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("owned");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("capture.json");
        std::fs::write(&path, b"take").unwrap();
        let hash = kaijutsu_cas::ContentHash::from_data(b"take");
        let job = Arc::new(Job { id:Uuid::new_v4(), node:"audio/test".into(), instance:"one".into(), owners:Vec::new(), path:Mutex::new(path.clone()), retired_paths:Mutex::new(Vec::new()),
            state:Mutex::new(State { phase:"uploading",bytes:4,hash:None,error:None,mime:Some(kaijutsu_audio::MIDI_HISTORY_MIME),protocol_error:false }),operation:tokio::sync::Mutex::new(()),cancel_poller:Mutex::new(CancelPollerState::default()) });
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let cas = d.kernel().cas().clone();
        let id = job.id;
        let expected = hash.clone();
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id":id,"state":"uploaded","bytes":4,"mime":kaijutsu_audio::MIDI_HISTORY_MIME,"hash":expected,"upload_path":path})).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            assert!(cas.exists(&expected), "CAS must contain verified material before release");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id":id,"state":"released"})).unwrap())).unwrap();
        });
        advance(d.kernel(), &job).await.unwrap();
        advance(d.kernel(), &job).await.unwrap();
        daemon.await.unwrap();
        assert_eq!(job.state.lock().phase,"complete");
        assert!(!dir.exists());
        assert!(d.kernel().cas().exists(&hash));
    }

    #[tokio::test]
    async fn cancellation_keeps_staging_until_writer_acknowledges_stop() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let owner = PrincipalId::new();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("owned");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("capture.json");
        std::fs::write(&path, b"part").unwrap();
        let job = Arc::new(Job { id:Uuid::new_v4(),node:"audio/test".into(),instance:"one".into(),owners:vec![owner],path:Mutex::new(path.clone()),retired_paths:Mutex::new(Vec::new()),
            state:Mutex::new(State { phase:"uploading",bytes:4,hash:None,error:None,mime:Some(kaijutsu_audio::MIDI_HISTORY_MIME),protocol_error:false }),operation:tokio::sync::Mutex::new(()),cancel_poller:Mutex::new(CancelPollerState::default()) });
        d.audio_keeps.insert(job.clone()).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(2);
        attach_node(&d, "audio/test", "one", Some(sender));
        let id = job.id;
        let remote_path = path.clone();
        let daemon = tokio::spawn(async move {
            for (action, state) in [("keep_cancel","cancelling"),("keep_status","cancelled")] {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, action);
                request.reply.send(Ok(serde_json::to_vec(&json!({"id":id,"state":state,"bytes":4,"mime":kaijutsu_audio::MIDI_HISTORY_MIME,"upload_path":remote_path})).unwrap())).unwrap();
            }
        });
        assert!(d.audio_keep_cancel(id, &caller_as(owner, owner)).await.is_ok());
        assert!(path.exists(), "writer has not acknowledged cancellation yet");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(job.state.lock().phase, "cancelled", "cancellation must apply terminal state");
        assert!(!path.exists());
        daemon.await.unwrap();
    }

    #[test]
    fn cleanup_is_idempotent_after_acknowledged_release() {
        let root = tempfile::tempdir().unwrap();
        let owned = root.path().join("owned");
        std::fs::create_dir(&owned).unwrap();
        let path = owned.join("capture.json");
        std::fs::write(&path, b"take").unwrap();
        cleanup(&path).unwrap();
        cleanup(&path).expect("retry after cleanup must not strand a released job");
        assert!(root.path().is_dir());
    }

    #[test]
    fn streaming_accept_checks_length_and_hash() {
        use kaijutsu_cas::ContentStore;
        let dir = tempfile::tempdir().unwrap();
        let cas = kaijutsu_cas::FileStore::at_path(dir.path().join("cas"));
        let path = dir.path().join("take.json");
        std::fs::write(&path, b"take").unwrap();
        let hash = kaijutsu_cas::ContentHash::from_data(b"take").to_string();
        let actual = kaijutsu_cas::ContentHash::from_data(b"take");
        assert!(accept_file(&cas, &path, 3, &hash, kaijutsu_audio::MIDI_HISTORY_MIME).is_err());
        assert!(accept_file(&cas, &path, 4, &kaijutsu_cas::ContentHash::from_data(b"wrong").to_string(), kaijutsu_audio::MIDI_HISTORY_MIME).is_err());
        assert!(!cas.exists(&actual), "hash mismatch must not publish the rejected object");
        assert_eq!(accept_file(&cas, &path, 4, &hash, kaijutsu_audio::MIDI_HISTORY_MIME).unwrap(), hash);
        #[cfg(unix)] {
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(accept_file(&cas, &link, 4, &hash, kaijutsu_audio::MIDI_HISTORY_MIME).is_err());
        }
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
            let job = Arc::new(Job { id: Uuid::new_v4(), node: "audio/test".into(), instance: "test".into(), owners: Vec::new(), path: Mutex::new(PathBuf::new()), retired_paths: Mutex::new(Vec::new()),
                state: Mutex::new(State { phase: "uploading", bytes:0,hash:None,error:None,mime:Some(kaijutsu_audio::MIDI_HISTORY_MIME),protocol_error:false }), operation: tokio::sync::Mutex::new(()), cancel_poller: Mutex::new(CancelPollerState::default()) });
            assert!(reported_path(&job, &json!({"upload_path":"/etc/passwd"})).is_err());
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

    /// A failed job held by `owners`, staged under a private temp directory.
    fn failed_job(owners: Vec<PrincipalId>, root: &Path) -> Arc<Job> {
        let dir = root.join("owned");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("capture.json");
        std::fs::write(&path, b"part").unwrap();
        Arc::new(Job { id: Uuid::new_v4(), node: "audio/test".into(), instance: "one".into(), owners,
            path: Mutex::new(path), retired_paths: Mutex::new(Vec::new()),
            state: Mutex::new(State { phase: "failed", bytes: 4, hash: None, error: Some("upload failed".into()), mime: Some(kaijutsu_audio::MIDI_HISTORY_MIME), protocol_error:false }),
            operation: tokio::sync::Mutex::new(()), cancel_poller: Mutex::new(CancelPollerState::default()) })
    }

    /// Only the job's own actor or requester reads or controls it. Anyone
    /// else, a sibling actor working for the same requester included, gets
    /// the answer an unknown id gets: no state, node, hash or error leaks,
    /// nothing reaches the daemon and nothing changes.
    #[tokio::test]
    async fn keep_controls_answer_only_the_jobs_owners() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        let root = tempfile::tempdir().unwrap();
        let (person, model, sibling) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let job = failed_job(vec![model, person], root.path());
        let id = job.id;
        d.audio_keeps.insert(job.clone()).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));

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
        assert!(job.retired_paths.lock().is_empty() && job.path.lock().exists(), "staging untouched");

        // The actor reads it from a new session (a reconnect)...
        let view = d.dispatch_audio(&argv(&["keep-status", &id.to_string()]), &house_caller_as(&d, model, person)).await;
        assert!(view.is_ok(), "{view:?}");

        // ...and the requester, acting directly, cancels it.
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_cancel");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id":id,"state":"cancelled","mime":kaijutsu_audio::MIDI_HISTORY_MIME})).unwrap())).unwrap();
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
        let root = tempfile::tempdir().unwrap();
        let job = failed_job(Vec::new(), root.path());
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({"id":params["id"],"state":"uploading","bytes":0,"mime":kaijutsu_audio::MIDI_HISTORY_MIME})).unwrap())).unwrap();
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
        cleanup_job(&job).unwrap();
    }

    #[test]
    fn accept_file_rejects_unlisted_mime() {
        let dir = tempfile::tempdir().unwrap();
        let cas = kaijutsu_cas::FileStore::at_path(dir.path().join("cas"));
        let path = dir.path().join("take.wav");
        std::fs::write(&path, b"take").unwrap();
        let hash = kaijutsu_cas::ContentHash::from_data(b"take").to_string();
        let error = accept_file(&cas, &path, 4, &hash, "text/html").unwrap_err();
        assert!(error.contains("not allowed"), "{error}");
    }

    #[tokio::test]
    async fn a_keep_with_no_joined_context_is_refused_before_any_peer_call() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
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
    fn a_pcm_upload_must_be_a_wav_with_a_pcm_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let cas = kaijutsu_cas::FileStore::at_path(dir.path().join("cas"));
        let check = |bytes: &[u8]| {
            let path = dir.path().join("take.wav");
            std::fs::write(&path, bytes).unwrap();
            let hash = kaijutsu_cas::ContentHash::from_data(bytes).to_string();
            accept_file(&cas, &path, bytes.len() as u64, &hash, kaijutsu_audio::PCM_WAV_MIME)
        };
        assert!(check(&test_pcm_wav(br#"{"kind":"pcm-wav"}"#)).is_ok());
        assert!(check(b"not a wav at all").unwrap_err().contains("not a PCM WAV"));
        assert!(check(&test_pcm_wav(br#"{"kind":"midi"}"#)).unwrap_err().contains("not a pcm-wav"));
        assert!(check(&test_pcm_wav(b"{oops")).unwrap_err().contains("not JSON"));
    }

    #[tokio::test]
    async fn a_pcm_keep_publishes_wav_to_cas_and_releases() {
        use kaijutsu_cas::ContentStore;
        let payload = test_pcm_wav(br#"{"kind":"pcm-wav","v":1}"#);
        let hash = kaijutsu_cas::ContentHash::from_data(&payload);
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon_payload = payload.clone();
        let daemon_hash = hash.to_string();
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            assert_eq!(params["source"], "pcm:bluebox:0");
            let id = params["id"].as_str().unwrap().to_string();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploading", "bytes": daemon_payload.len(), "mime": kaijutsu_audio::PCM_WAV_MIME,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            std::fs::write(&upload_path, &daemon_payload).unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploaded", "bytes": daemon_payload.len(), "mime": kaijutsu_audio::PCM_WAV_MIME,
                "hash": daemon_hash, "upload_path": upload_path,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id": id, "state": "released", "mime": kaijutsu_audio::PCM_WAV_MIME})).unwrap())).unwrap();
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "pcm:bluebox:0".into(), Uuid::new_v4(), 10, &caller).await;
        assert!(kept.is_ok(), "PCM keep must be accepted: {kept:?}");
        let id: Uuid = match &kept { KjResult::Ok { data: Some(view), .. } => view["id"].as_str().unwrap().parse().unwrap(), _ => unreachable!() };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let value: Value = serde_json::from_str(d.audio_keep_status(id, &caller).message()).unwrap();
            if value["state"] == "complete" { break; }
            assert!(std::time::Instant::now() < deadline, "PCM keep did not complete: {value}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        daemon.await.unwrap();
        assert_eq!(d.kernel().cas().inspect(&hash).unwrap().unwrap().mime_type, kaijutsu_audio::PCM_WAV_MIME);
        assert_eq!(d.kernel().cas().retrieve(&hash).unwrap().unwrap(), payload);
    }

    fn inventory_fixture() -> Value {
        json!({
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(64);
        attach_node(&d, "audio/test", "one", Some(sender));
        let keeps = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = keeps.clone();
        let daemon = tokio::spawn(async move {
            let mut takes: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
            while let Some(request) = receiver.recv().await {
                let params: Value = serde_json::from_slice(&request.params).unwrap();
                let reply = match request.action.as_str() {
                    "inventory" => inventory_fixture(),
                    "keep" => {
                        seen.lock().push(params.clone());
                        let source = params["source"].as_str().unwrap();
                        let start = params["window"]["start_epoch_ns"].as_u64().expect("a snapshot keep names its window");
                        let (mime, payload) = if source.starts_with("pcm:") {
                            (kaijutsu_audio::PCM_WAV_MIME, test_pcm_wav(format!(r#"{{"kind":"pcm-wav","start":{start}}}"#).as_bytes()))
                        } else {
                            (kaijutsu_audio::MIDI_HISTORY_MIME, format!(r#"{{"kind":"midi-history","start":{start}}}"#).into_bytes())
                        };
                        let id = params["id"].as_str().unwrap().to_string();
                        takes.insert(id.clone(), (params["upload_path"].as_str().unwrap().to_string(), payload.clone()));
                        json!({"id": id, "state": "uploading", "bytes": payload.len(), "mime": mime})
                    }
                    "keep_status" => {
                        let id = params["id"].as_str().unwrap();
                        let (path, payload) = takes[id].clone();
                        std::fs::write(&path, &payload).unwrap();
                        let mime = if payload.starts_with(b"RIFF") { kaijutsu_audio::PCM_WAV_MIME } else { kaijutsu_audio::MIDI_HISTORY_MIME };
                        json!({"id": id, "state": "uploaded", "bytes": payload.len(), "mime": mime,
                            "hash": kaijutsu_cas::ContentHash::from_data(&payload).to_string(), "upload_path": path})
                    }
                    "keep_release" => json!({"id": params["id"], "state": "released"}),
                    other => panic!("unexpected action {other}"),
                };
                let _ = request.reply.send(Ok(serde_json::to_vec(&reply).unwrap()));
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
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(64);
        attach_node(d, "audio/test", "one", Some(sender));
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = actions.clone();
        tokio::spawn(async move {
            let mut takes: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
            while let Some(request) = receiver.recv().await {
                seen.lock().push(request.action.clone());
                let params: Value = serde_json::from_slice(&request.params).unwrap();
                let reply = match request.action.as_str() {
                    "inventory" => inventory_fixture(),
                    "keep" => {
                        let payload = br#"{"kind":"midi-history"}"#.to_vec();
                        let id = params["id"].as_str().unwrap().to_string();
                        takes.insert(id.clone(), (params["upload_path"].as_str().unwrap().to_string(), payload.clone()));
                        json!({"id": id, "state": "uploading", "bytes": payload.len(), "mime": kaijutsu_audio::MIDI_HISTORY_MIME})
                    }
                    "keep_status" => {
                        let id = params["id"].as_str().unwrap();
                        let (path, payload) = takes[id].clone();
                        std::fs::write(&path, &payload).unwrap();
                        json!({"id": id, "state": "uploaded", "bytes": payload.len(), "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "hash": kaijutsu_cas::ContentHash::from_data(&payload).to_string(), "upload_path": path})
                    }
                    "keep_release" => json!({"id": params["id"], "state": "released"}),
                    other => panic!("unexpected action {other}"),
                };
                let _ = request.reply.send(Ok(serde_json::to_vec(&reply).unwrap()));
            }
        });
        actions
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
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
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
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
    async fn ack_errors_preserve_ambiguous_staging_for_lost_reply_and_refusal() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            request.reply.send(Err("keep refused for test".into())).unwrap();
            // A dropped reply / transport timeout reaches the kernel through
            // the same reply error channel as an explicit refusal.
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            drop(request);
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let refused = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!refused.is_ok(), "explicit refusal must fail: {refused:?}");
        assert!(refused.message().contains("no confirmed protection acknowledgement"), "{}", refused.message());
        let lost = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!lost.is_ok(), "lost acknowledgement must fail: {lost:?}");
        assert!(lost.message().contains("no confirmed protection acknowledgement"), "{}", lost.message());
        daemon.await.unwrap();
        let jobs = d.audio_keeps.0.lock();
        assert_eq!(jobs.len(), 2);
        for job in jobs.values() {
            let view = job.view();
            assert_eq!(view["state"], "reserving");
            assert_eq!(view["protection"], "unconfirmed");
            assert!(view["error"].as_str().is_some_and(|error| !error.is_empty()));
            let path = job.path.lock().clone();
            assert!(path.parent().expect("staging parent").is_dir(), "ambiguous staging must be preserved: {}", path.display());
            cleanup(&path).unwrap();
        }
    }
    #[tokio::test]
    async fn midi_ack_retry_and_status_publish_and_release() {
        use kaijutsu_cas::ContentStore;
        let payload = b"{\"v\":1,\"kind\":\"midi-history\"}".to_vec();
        let hash = kaijutsu_cas::ContentHash::from_data(&payload);

        // Keep: ack, uploaded status, release.
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon_payload = payload.clone();
        let daemon_hash = hash.to_string();
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            let id = params["id"].as_str().unwrap().to_string();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploading", "bytes": daemon_payload.len(),
                "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            std::fs::write(&upload_path, &daemon_payload).unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploaded", "bytes": daemon_payload.len(),
                "hash": daemon_hash, "upload_path": upload_path,
                "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id": id, "state": "released"})).unwrap())).unwrap();
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        if !kept.is_ok() {
            daemon.abort();
            let jobs = d.audio_keeps.0.lock();
            for job in jobs.values() { let _ = cleanup(&job.path.lock()); }
            panic!("the keep ack must be accepted: {kept:?}");
        }
        let id: Uuid = match &kept { KjResult::Ok { data: Some(view), .. } => view["id"].as_str().unwrap().parse().unwrap(), _ => unreachable!() };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let status = d.audio_keep_status(id, &caller);
            let value: Value = serde_json::from_str(status.message()).unwrap();
            if value["state"] == "complete" { break; }
            assert!(std::time::Instant::now() < deadline, "keep did not complete: {value}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        daemon.await.unwrap();
        assert!(d.kernel().cas().exists(&hash));
        assert_eq!(d.kernel().cas().inspect(&hash).unwrap().unwrap().mime_type, kaijutsu_audio::MIDI_HISTORY_MIME);
        assert_eq!(d.kernel().cas().retrieve(&hash).unwrap().unwrap(), payload);

        // Retry of a failed job: retry ack, uploaded status, release.
        let root = tempfile::tempdir().unwrap();
        let job = failed_job(vec![person], root.path());
        let id = job.id;
        d.audio_keeps.insert(job.clone()).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon_payload = payload.clone();
        let daemon_hash = hash.to_string();
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_retry");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": params["id"], "state": "uploading", "bytes": daemon_payload.len(),
                "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            std::fs::write(&upload_path, &daemon_payload).unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": params["id"], "state": "uploaded", "bytes": daemon_payload.len(),
                "hash": daemon_hash, "upload_path": upload_path,
                "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_release");
            request.reply.send(Ok(serde_json::to_vec(&json!({"id": params["id"], "state": "released"})).unwrap())).unwrap();
        });
        let retried = d.audio_keep_retry(id, &caller).await;
        if !retried.is_ok() || serde_json::from_str::<Value>(retried.message()).unwrap()["state"] != "uploading" {
            daemon.abort();
            let _ = cleanup_job(&job);
            panic!("the retry must reach uploading: {retried:?}");
        }
        advance(d.kernel(), &job).await.unwrap();
        daemon.await.unwrap();
        assert_eq!(job.state.lock().phase, "complete");
        assert_eq!(job.state.lock().error, None);
        assert_eq!(d.kernel().cas().retrieve(&hash).unwrap().unwrap(), payload);
    }

    #[tokio::test]
    async fn midi_reply_without_mime_is_refused_before_publication() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            std::fs::write(&upload_path, b"take").unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": params["id"], "state": "uploading", "bytes": 4, "upload_path": upload_path,
            })).unwrap())).unwrap();
            let _ = receiver.recv().await;
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        let path = job.path.lock().clone();
        daemon.abort();
        let _ = daemon.await;
        let (phase, protocol_error, error) = {
            let state = job.state.lock();
            (state.phase, state.protocol_error, state.error.clone())
        };
        assert!(path.parent().unwrap().is_dir(), "ambiguous staging must be preserved");
        cleanup(&path).unwrap();
        assert!(!kept.is_ok(), "a MIME-less MIDI reply must be refused: {kept:?}");
        assert_eq!(phase, "reserving");
        assert!(protocol_error);
        assert!(error.as_deref().is_some_and(|error| error.contains("MIME")), "{error:?}");
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
    }

    #[tokio::test]
    async fn explicit_wav_or_malformed_mime_is_refused_before_publication() {
        use kaijutsu_cas::ContentStore;
        for mime in [json!("audio/wav"), json!(7), json!("text/html"), json!({"bad": true})] {
            let d = crate::kj::test_helpers::test_dispatcher().await;
            d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
            attach_node(&d, "audio/test", "one", Some(sender));
            let mime_for_daemon = mime.clone();
            let daemon = tokio::spawn(async move {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.action, "keep");
                let params: Value = serde_json::from_slice(&request.params).unwrap();
                let upload_path = params["upload_path"].as_str().unwrap().to_string();
                std::fs::write(&upload_path, b"take").unwrap();
                request.reply.send(Ok(serde_json::to_vec(&json!({
                    "id": params["id"], "state": "uploading", "bytes": 4,
                    "mime": mime_for_daemon, "upload_path": upload_path,
                })).unwrap())).unwrap();
                let _ = receiver.recv().await;
            });
            let person = PrincipalId::new();
            let caller = caller_as(person, person);
            let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
            assert!(!kept.is_ok(), "mime {mime} must be refused: {kept:?}");
            let jobs = d.audio_keeps.0.lock();
            assert_eq!(jobs.len(), 1);
            let job = jobs.values().next().cloned().unwrap();
            assert_eq!(job.state.lock().phase, "reserving");
            assert_eq!(job.state.lock().hash, None);
            assert!(job.state.lock().error.as_deref().is_some_and(|error| error.contains("MIME")));
            assert!(job.state.lock().protocol_error);
            assert!(job.path.lock().parent().unwrap().is_dir(), "ambiguous staging must be preserved");
            assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
            // Even if a later status omits MIME, the poisoned job cannot publish.
            drop(jobs);
            assert!(advance(d.kernel(), &job).await.is_err());
            assert_eq!(job.state.lock().hash, None);
            assert_ne!(job.state.lock().phase, "complete");
            assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
            let path = job.path.lock().clone();
            cleanup(&path).unwrap();
            daemon.abort();
            let _ = daemon.await;
        }
    }

    #[tokio::test]
    async fn contradictory_status_or_retry_mime_is_refused_without_cas_publication() {
        use kaijutsu_cas::ContentStore;
        let payload = b"{\"v\":1}".to_vec();
        let hash = kaijutsu_cas::ContentHash::from_data(&payload);
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon_payload = payload.clone();
        let daemon_hash = hash.to_string();
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            let id = params["id"].as_str().unwrap().to_string();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploading", "bytes": daemon_payload.len(),
                "mime": kaijutsu_audio::MIDI_HISTORY_MIME, "upload_path": upload_path,
            })).unwrap())).unwrap();
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_status");
            std::fs::write(&upload_path, &daemon_payload).unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": id, "state": "uploaded", "bytes": daemon_payload.len(),
                "hash": daemon_hash, "mime": kaijutsu_audio::PCM_WAV_MIME,
                "upload_path": upload_path,
            })).unwrap())).unwrap();
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(kept.is_ok(), "{kept:?}");
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        advance(d.kernel(), &job).await.unwrap_err();
        assert!(job.state.lock().protocol_error);
        assert_eq!(job.state.lock().hash, None);
        assert_ne!(job.state.lock().phase, "complete");
        assert!(!d.kernel().cas().exists(&hash), "contradictory status MIME must not publish");
        assert!(advance(d.kernel(), &job).await.is_err());
        assert!(!d.kernel().cas().exists(&hash));
        assert!(job.path.lock().parent().unwrap().is_dir(), "ambiguous staging must be preserved");
        daemon.await.unwrap();
        cleanup_job(&job).unwrap();

        // Retry ack with explicit WAV on a MIDI job.
        let root = tempfile::tempdir().unwrap();
        let job = failed_job(vec![person], root.path());
        let id = job.id;
        d.audio_keeps.insert(job.clone()).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(4);
        attach_node(&d, "audio/test", "one", Some(sender));
        let daemon = tokio::spawn(async move {
            let request = receiver.recv().await.unwrap();
            assert_eq!(request.action, "keep_retry");
            let params: Value = serde_json::from_slice(&request.params).unwrap();
            let upload_path = params["upload_path"].as_str().unwrap().to_string();
            std::fs::write(&upload_path, b"take").unwrap();
            request.reply.send(Ok(serde_json::to_vec(&json!({
                "id": params["id"], "state": "uploading", "bytes": 4,
                "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
            })).unwrap())).unwrap();
        });
        let retried = d.audio_keep_retry(id, &caller).await;
        let view: Value = serde_json::from_str(retried.message()).unwrap();
        assert_ne!(view["state"], "uploading");
        assert!(view["error"].as_str().is_some_and(|error| error.contains("MIME")));
        assert!(job.state.lock().protocol_error);
        assert_eq!(job.state.lock().hash, None);
        assert!(job.path.lock().parent().unwrap().is_dir(), "ambiguous staging must be preserved");
        assert!(advance(d.kernel(), &job).await.is_err());
        daemon.await.unwrap();
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
        assert!(job.path.lock().parent().unwrap().is_dir());
        cleanup_job(&job).unwrap();
    }

    #[tokio::test]
    async fn cancellation_reconciles_after_protocol_error_and_cleans_staging_and_slot() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_daemon = seen.clone();
        let daemon = tokio::spawn(async move {
            let mut upload_path = String::new();
            while let Some(request) = receiver.recv().await {
                seen_daemon.lock().push(request.action.clone());
                match request.action.as_str() {
                    "keep" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        upload_path = params["upload_path"].as_str().unwrap().to_string();
                        std::fs::write(&upload_path, b"take").unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "uploading", "bytes": 4,
                            "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_cancel" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "cancelling", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_status" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "cancelled", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    other => panic!("unexpected action during cancellation: {other}"),
                }
            }
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!kept.is_ok(), "bad MIME ack must be refused: {kept:?}");
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        assert!(job.state.lock().protocol_error);
        let path = job.path.lock().clone();
        assert!(path.parent().unwrap().is_dir(), "staged material must exist before cancel");
        let cancelled = d.audio_keep_cancel(job.id, &caller).await;
        assert!(cancelled.is_ok(), "{cancelled:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let (phase, error) = {
            let state = job.state.lock();
            (state.phase, state.error.clone())
        };
        if phase != "cancelled" {
            daemon.abort();
            let _ = daemon.await;
            let _ = cleanup_job(&job);
            panic!(
                "cancellation did not reconcile; state={phase} error={error:?} staging_exists={}",
                path.parent().unwrap().exists()
            );
        }
        assert!(!path.parent().unwrap().exists(), "staging must be removed after cancelled");
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
        assert_eq!(job.state.lock().hash, None);
        assert_eq!(
            d.audio_keeps.0.lock().values()
                .filter(|job| !terminal(job.state.lock().phase))
                .count(),
            0
        );
        let retry = d.audio_keep_retry(job.id, &caller).await;
        assert!(!retry.is_ok(), "a cancelled job is not retryable: {retry:?}");
        daemon.abort();
        let _ = daemon.await;
        let actions = seen.lock().clone();
        assert_eq!(actions.iter().filter(|action| *action == "keep").count(), 1);
        assert_eq!(actions.iter().filter(|action| *action == "keep_cancel").count(), 1);
        assert!(actions.iter().any(|action| action == "keep_status"));
        assert!(!actions.iter().any(|action| action == "keep_release" || action == "keep_retry"));
    }

    #[tokio::test]
    async fn ambiguous_or_unexpected_cancel_status_quarantines_without_cleanup() {
        use kaijutsu_cas::ContentStore;
        enum StatusReply {
            Json(&'static str, bool),
            Drop,
        }
        for (case, reply, expected_error) in [
            ("unexpected uploaded", StatusReply::Json("uploaded", true), "unexpected audio keep status"),
            ("mismatched id", StatusReply::Json("cancelled", false), "different keep id"),
            ("ambiguous reply", StatusReply::Drop, "dropped reply"),
        ] {
            let d = crate::kj::test_helpers::test_dispatcher().await;
            d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
            let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
            attach_node(&d, "audio/test", "one", Some(sender));
            let daemon = tokio::spawn(async move {
                let mut upload_path = String::new();
                while let Some(request) = receiver.recv().await {
                    match request.action.as_str() {
                        "keep" => {
                            let params: Value = serde_json::from_slice(&request.params).unwrap();
                            upload_path = params["upload_path"].as_str().unwrap().to_string();
                            std::fs::write(&upload_path, b"take").unwrap();
                            request.reply.send(Ok(serde_json::to_vec(&json!({
                                "id": params["id"], "state": "uploading", "bytes": 4,
                                "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
                            })).unwrap())).unwrap();
                        }
                        "keep_cancel" => {
                            let params: Value = serde_json::from_slice(&request.params).unwrap();
                            request.reply.send(Ok(serde_json::to_vec(&json!({
                                "id": params["id"], "state": "cancelling", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                                "upload_path": upload_path,
                            })).unwrap())).unwrap();
                        }
                        "keep_status" => {
                            let params: Value = serde_json::from_slice(&request.params).unwrap();
                            match &reply {
                                StatusReply::Drop => drop(request),
                                StatusReply::Json(state, id_matches) => {
                                    let id = if *id_matches {
                                        params["id"].as_str().unwrap().to_string()
                                    } else {
                                        Uuid::new_v4().to_string()
                                    };
                                    request.reply.send(Ok(serde_json::to_vec(&json!({
                                        "id": id, "state": state, "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                                        "upload_path": upload_path,
                                    })).unwrap())).unwrap();
                                }
                            }
                        }
                        "keep_release" | "keep_retry" => panic!("unexpected {case} daemon action"),
                        _ => {}
                    }
                }
            });
            let person = PrincipalId::new();
            let caller = caller_as(person, person);
            let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
            assert!(!kept.is_ok(), "{case}: bad ack must fail: {kept:?}");
            let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
            let path = job.path.lock().clone();
            let cancelled = d.audio_keep_cancel(job.id, &caller).await;
            assert!(cancelled.is_ok(), "{case}: {cancelled:?}");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            loop {
                let error = job.state.lock().error.clone();
                if error.as_deref().is_some_and(|error| error.contains(expected_error)) {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    daemon.abort();
                    let _ = cleanup_job(&job);
                    panic!("{case}: expected error containing {expected_error:?}, got {error:?}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let (phase, hash) = {
                let state = job.state.lock();
                (state.phase, state.hash.clone())
            };
            assert_eq!(phase, "cancelling", "{case}: quarantined job stays nonterminal");
            assert_eq!(hash, None, "{case}: no publication");
            assert!(path.parent().unwrap().is_dir(), "{case}: staging retained for quarantine");
            assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
            assert_eq!(
                d.audio_keeps.0.lock().values()
                    .filter(|job| !terminal(job.state.lock().phase))
                    .count(),
                1,
                "{case}: quarantined job keeps its active slot"
            );
            daemon.abort();
            let _ = daemon.await;
            cleanup_job(&job).unwrap();
        }
    }

    #[tokio::test]
    async fn cancel_rearms_after_failed_attempt_and_cleans_without_third_cancel() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(8);
        attach_node(&d, "audio/test", "one", Some(sender));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let actions_daemon = actions.clone();
        let daemon = tokio::spawn(async move {
            let mut upload_path = String::new();
            let mut status_calls = 0usize;
            while let Some(request) = receiver.recv().await {
                actions_daemon.lock().push(request.action.clone());
                match request.action.as_str() {
                    "keep" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        upload_path = params["upload_path"].as_str().unwrap().to_string();
                        std::fs::write(&upload_path, b"take").unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "uploading", "bytes": 4,
                            "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_cancel" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "cancelling", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_status" => {
                        status_calls += 1;
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        if status_calls == 1 {
                            drop(request);
                        } else {
                            request.reply.send(Ok(serde_json::to_vec(&json!({
                                "id": params["id"], "state": "cancelled", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                                "upload_path": upload_path,
                            })).unwrap())).unwrap();
                        }
                    }
                    other => panic!("unexpected action: {other}"),
                }
            }
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!kept.is_ok());
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        let path = job.path.lock().clone();
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let (error, active) = {
                let state = job.state.lock();
                let active = job.cancel_poller.lock().active;
                (state.error.clone(), active)
            };
            if error.as_deref().is_some_and(|error| error.contains("dropped reply")) && !active {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("first cancel attempt did not fail and clear poller: error={error:?} active={active}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(path.parent().unwrap().is_dir(), "failed poller must quarantine staging");
        assert_eq!(job.state.lock().phase, "cancelling");
        // A stranger cannot re-arm or clean the job.
        let stranger = PrincipalId::new();
        assert!(!d.audio_keep_cancel(job.id, &caller_as(stranger, stranger)).await.is_ok());
        assert!(path.parent().unwrap().is_dir());
        // A fresh authorized owner cancel re-arms and cleans without a third cancel.
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(job.state.lock().phase, "cancelled");
        assert!(!path.parent().unwrap().exists());
        assert_eq!(
            d.audio_keeps.0.lock().values().filter(|job| !terminal(job.state.lock().phase)).count(),
            0
        );
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
        assert!(!job.cancel_poller.lock().active);
        daemon.abort();
        let _ = daemon.await;
        let seen = actions.lock().clone();
        assert_eq!(seen.iter().filter(|action| *action == "keep_cancel").count(), 2);
        assert_eq!(seen.iter().filter(|action| *action == "keep_status").count(), 2);
        assert!(!seen.iter().any(|action| action == "keep_release" || action == "keep_retry"));
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_cancel_keeps_one_active_poller() {
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(16);
        attach_node(&d, "audio/test", "one", Some(sender));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let actions_daemon = actions.clone();
        let daemon = tokio::spawn(async move {
            let mut upload_path = String::new();
            let mut status_calls = 0usize;
            while let Some(request) = receiver.recv().await {
                actions_daemon.lock().push(request.action.clone());
                match request.action.as_str() {
                    "keep" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        upload_path = params["upload_path"].as_str().unwrap().to_string();
                        std::fs::write(&upload_path, b"take").unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "uploading", "bytes": 4,
                            "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_cancel" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "cancelling", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_status" => {
                        status_calls += 1;
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        let state = if status_calls == 1 { "cancelling" } else { "cancelled" };
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": state, "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    other => panic!("unexpected action: {other}"),
                }
            }
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!kept.is_ok());
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        // Duplicate explicit cancel while the poller is active.
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        // Each poller asks once per interval, and on a paused clock every one
        // that was due has asked before the test runs again.
        tokio::time::sleep(CANCEL_POLL_INTERVAL + std::time::Duration::from_millis(50)).await;
        let asked = actions.lock().iter().filter(|action| *action == "keep_status").count();
        assert_eq!(asked, 1, "duplicate cancel must not spawn a second poller");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(job.state.lock().phase, "cancelled");
        while job.cancel_poller.lock().active {
            assert!(std::time::Instant::now() < deadline, "the poller never stopped");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        daemon.abort();
        let _ = daemon.await;
        let seen = actions.lock().clone();
        assert_eq!(seen.iter().filter(|action| *action == "keep_cancel").count(), 2);
        assert_eq!(seen.iter().filter(|action| *action == "keep_status").count(), 2, "two polls finish the cancel");
        assert!(!seen.iter().any(|action| action == "keep_release" || action == "keep_retry"));
    }

    #[tokio::test]
    async fn cancel_polling_is_bounded_and_rearms_after_timeout() {
        use kaijutsu_cas::ContentStore;
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(64);
        attach_node(&d, "audio/test", "one", Some(sender));
        let finish = Arc::new(AtomicBool::new(false));
        let finish_daemon = finish.clone();
        let statuses = Arc::new(Mutex::new(0usize));
        let statuses_daemon = statuses.clone();
        let actions = Arc::new(Mutex::new(Vec::new()));
        let actions_daemon = actions.clone();
        let daemon = tokio::spawn(async move {
            let mut upload_path = String::new();
            while let Some(request) = receiver.recv().await {
                actions_daemon.lock().push(request.action.clone());
                match request.action.as_str() {
                    "keep" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        upload_path = params["upload_path"].as_str().unwrap().to_string();
                        std::fs::write(&upload_path, b"take").unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "uploading", "bytes": 4,
                            "mime": kaijutsu_audio::PCM_WAV_MIME, "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_cancel" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "cancelling", "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_status" => {
                        *statuses_daemon.lock() += 1;
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        let state = if finish_daemon.load(Ordering::SeqCst) { "cancelled" } else { "cancelling" };
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": state, "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    other => panic!("unexpected action: {other}"),
                }
            }
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(!kept.is_ok());
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        let path = job.path.lock().clone();
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let (error, active) = {
                let state = job.state.lock();
                let active = job.cancel_poller.lock().active;
                (state.error.clone(), active)
            };
            if error.as_deref().is_some_and(|error| error.contains("timed out")) && !active {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("bounded cancel polling did not stop: error={error:?} active={active}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(*statuses.lock(), MAX_CANCEL_POLLS, "poll count must be bounded");
        assert_eq!(job.state.lock().phase, "cancelling");
        assert!(path.parent().unwrap().is_dir(), "timeout quarantine keeps staging");
        assert_eq!(
            d.audio_keeps.0.lock().values().filter(|job| !terminal(job.state.lock().phase)).count(),
            1
        );
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
        finish.store(true, Ordering::SeqCst);
        assert!(d.audio_keep_cancel(job.id, &caller).await.is_ok());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(job.state.lock().phase, "cancelled");
        assert!(!path.parent().unwrap().exists());
        assert!(!job.cancel_poller.lock().active);
        daemon.abort();
        let _ = daemon.await;
        let seen = actions.lock().clone();
        assert_eq!(seen.iter().filter(|action| *action == "keep_cancel").count(), 2);
        assert!(!seen.iter().any(|action| action == "keep_release" || action == "keep_retry"));
    }

    #[tokio::test]
    async fn dropped_cancel_ack_then_cancelling_status_schedules_cleanup() {
        use kaijutsu_cas::ContentStore;
        let d = crate::kj::test_helpers::test_dispatcher().await;
        d.kernel().mount("/tmp", crate::vfs::LocalBackend::new("/tmp")).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<AudioRequest>(16);
        attach_node(&d, "audio/test", "one", Some(sender));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let actions_daemon = actions.clone();
        let daemon = tokio::spawn(async move {
            let mut upload_path = String::new();
            let mut status_calls = 0usize;
            while let Some(request) = receiver.recv().await {
                actions_daemon.lock().push(request.action.clone());
                match request.action.as_str() {
                    "keep" => {
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        upload_path = params["upload_path"].as_str().unwrap().to_string();
                        std::fs::write(&upload_path, b"take").unwrap();
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": "uploading", "bytes": 4,
                            "mime": kaijutsu_audio::MIDI_HISTORY_MIME, "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    "keep_cancel" => drop(request),
                    "keep_status" => {
                        status_calls += 1;
                        let params: Value = serde_json::from_slice(&request.params).unwrap();
                        let state = if status_calls == 1 { "cancelling" } else { "cancelled" };
                        request.reply.send(Ok(serde_json::to_vec(&json!({
                            "id": params["id"], "state": state, "bytes": 4, "mime": kaijutsu_audio::MIDI_HISTORY_MIME,
                            "upload_path": upload_path,
                        })).unwrap())).unwrap();
                    }
                    other => panic!("unexpected action {other}"),
                }
            }
        });
        let person = PrincipalId::new();
        let caller = caller_as(person, person);
        let kept = d.audio_keep("audio/test".into(), "24:0".into(), Uuid::new_v4(), 1, &caller).await;
        assert!(kept.is_ok(), "{kept:?}");
        let job = d.audio_keeps.0.lock().values().next().cloned().unwrap();
        let path = job.path.lock().clone();
        assert!(path.parent().unwrap().is_dir());
        let cancelled = d.audio_keep_cancel(job.id, &caller).await;
        assert!(cancelled.is_ok(), "{cancelled:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        loop {
            let phase = job.state.lock().phase;
            if phase == "cancelled" || std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let (phase, error) = {
            let state = job.state.lock();
            (state.phase, state.error.clone())
        };
        if phase != "cancelled" {
            daemon.abort();
            let _ = daemon.await;
            let staging = path.parent().unwrap().exists();
            let _ = cleanup_job(&job);
            panic!("cancel cleanup did not run after validated cancelling status: phase={phase} error={error:?} staging_exists={staging}");
        }
        assert!(!path.parent().unwrap().exists());
        assert_eq!(job.state.lock().hash, None);
        assert_eq!(
            d.audio_keeps.0.lock().values().filter(|job| !terminal(job.state.lock().phase)).count(),
            0
        );
        assert!(!d.kernel().cas().exists(&kaijutsu_cas::ContentHash::from_data(b"take")));
        daemon.abort();
        let _ = daemon.await;
        let seen = actions.lock().clone();
        assert_eq!(seen.iter().filter(|action| *action == "keep_cancel").count(), 1);
        assert!(seen.iter().filter(|action| *action == "keep_status").count() >= 2);
        assert!(!seen.iter().any(|action| action == "keep_release" || action == "keep_retry"));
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
