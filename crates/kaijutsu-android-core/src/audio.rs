//! Pocket audio cue monitor & CAS clip decoder for Android.
//!
//! Subscribes to the kernel's `RenderCue` feed on the existing `ActorHandle`
//! (no `attachAudioNode` or `audio/<host>` identity required — passive listener
//! only), resolves CAS audio blobs lazily over SFTP into app-private storage,
//! enforces `docs/time.md` staleness/flush contracts, and decodes WAV/OGG media
//! into normalized 48 kHz stereo `i16` PCM frames for Android's `AudioTrack`.

use std::collections::{HashSet, VecDeque};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kaijutsu_audio::{
    BeatRef, CLIP_MIME, Clip, CuePayload, LocalBeat, PREPARE_MIME, REF_STALE_MAX,
    RENDER_FLUSH_MIME, RefDisposition, RenderCue, StampAge, stamp_age,
};
use kaijutsu_cas::{CasConfig, ContentHash, ContentStore, FileStore};
use kaijutsu_client::{
    ActorHandle, CasResolver, KernelClockHandle, ResolveSource, ServerEvent, SftpClient, SftpError,
    SshClient, SshConfig,
};
use kaijutsu_types::SSH_SFTP_SUBSYSTEM;
use parking_lot::{Condvar, Mutex};
use russh_sftp::{
    client::SftpSession,
    protocol::{FileAttributes, OpenFlags},
};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};
use uuid::Uuid;

/// Hard upper bound on a single mobile recorded audio clip upload (4 MiB ≈ 125 s
/// at 16 kHz mono 16-bit PCM).
pub const MAX_CLIP_UPLOAD_BYTES: usize = 4 * 1024 * 1024;
const SFTP_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
const SFTP_UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Normalized output sample rate delivered to Android's `AudioTrack`.
pub const OUTPUT_SAMPLE_RATE: u32 = 48_000;
/// Normalized output channel count (stereo interleaved `i16` little-endian).
pub const OUTPUT_CHANNELS: u16 = 2;

/// Binary frame tag for an error reply over `jbyteArray`.
pub const FRAME_ERROR: u8 = 0;
/// Binary frame tag for [`AudioOutputEvent::PlayPcm`].
pub const FRAME_PLAY_PCM: u8 = 1;
/// Binary frame tag for [`AudioOutputEvent::Flush`].
pub const FRAME_FLUSH: u8 = 2;

/// Max lateness past a backdated deadline before a stamped CAS cue drops loud.
/// Matches `kaijutsu_audio_runtime::audio_sched::GRACE`.
pub const GRACE: Duration = Duration::from_millis(100);

/// Per-object SFTP fetch timeout (recovers dead idle sockets after network changes).
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard upper bound on decoded clip duration (prevents OOM on malformed blobs).
const MAX_DECODED_SECONDS: usize = 180;

/// Max queued audio output events waiting for Android to drain.
const MAX_QUEUED_EVENTS: usize = 16;

/// Decoded 48 kHz stereo `i16` little-endian PCM clip ready for Android `AudioTrack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: u16,
    pub pcm16_le: Vec<u8>,
}

/// Event emitted from Rust to Android's `AudioMonitorPlayer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioOutputEvent {
    PlayPcm {
        delay_ms: u64,
        sample_rate: u32,
        channels: u16,
        label: String,
        pcm16_le: Vec<u8>,
    },
    Flush,
}

/// Serializable monitor status snapshot for Android UI / diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileAudioStatus {
    pub enabled: bool,
    pub cues_played: u64,
    pub cues_dropped_late: u64,
    pub last_label: Option<String>,
    pub last_error: Option<String>,
}

/// Live `BeatSync` transport snapshot interpolated smoothly at 60 fps in Android UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct MobileBeatSnapshot {
    pub active: bool,
    /// Fractional beat coordinate at the moment this snapshot was taken.
    pub beat: f64,
    /// Tempo in beats per second (120 BPM == 2.0).
    pub tempo_bps: f64,
    /// Tempo in BPM (`tempo_bps * 60.0`).
    pub bpm: f64,
}

/// Content-free Stand Mode telemetry snapshot (clock + audio pipeline + CAS +
/// beat state) for on-device A/V sync tuning and coordinator agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MobileStandTelemetry {
    pub v: u32,
    pub device: String,
    pub mode: String,
    pub clock_offset_ms: Option<f64>,
    pub clock_uncertainty_ms: Option<f64>,
    pub clock_samples: usize,
    pub clock_dialed_in: bool,
    pub monitor_enabled: bool,
    pub audio_route: String,
    pub measured_latency_ms: u64,
    pub latency_source: String,
    pub manual_nudge_ms: i64,
    pub display_hz: u32,
    pub effective_visual_offset_ms: i64,
    pub underrun_count: u64,
    pub cues_played: u64,
    pub cues_dropped_late: u64,
    pub last_cue_error: Option<String>,
    pub cas_hits: u64,
    pub cas_misses: u64,
    pub last_abc_engrave_ms: u64,
    pub beat_active: bool,
    pub bpm: f64,
}

/// Compute `delay_ms` for a scheduled cue, back-dating by Android's measured
/// hardware `AudioTrack` output latency so acoustic playback lands on the
/// kernel beat grid alongside `moltar`.
pub fn compute_compensated_delay_ms(
    deadline: Instant,
    now: Instant,
    output_latency_ms: u64,
) -> u64 {
    let raw = deadline.saturating_duration_since(now);
    let comp = raw.saturating_sub(Duration::from_millis(output_latency_ms.min(600)));
    comp.as_millis() as u64
}

// ── Binary framing across JNI (`jbyteArray`) ─────────────────────────────

/// Encode an error string for JNI `jbyteArray` entrypoints (`tag = 0`).
pub fn encode_error_frame(msg: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + msg.len());
    out.push(FRAME_ERROR);
    out.extend_from_slice(msg.as_bytes());
    out
}

/// Encode an [`AudioOutputEvent`] into a compact big-endian header + raw PCM
/// payload suitable for direct JNI `jbyteArray` transfer (no base64/JSON).
///
/// Layout:
/// - `Flush`: `[2]`
/// - `PlayPcm`:
///   - `[0]`: `1`
///   - `[1..9]`: `delay_ms` (`u64` BE)
///   - `[9..13]`: `sample_rate` (`u32` BE)
///   - `[13..15]`: `channels` (`u16` BE)
///   - `[15..17]`: `label_len` (`u16` BE)
///   - `[17..17+label_len]`: UTF-8 label bytes
///   - `[17+label_len..]`: little-endian signed 16-bit interleaved PCM samples
pub fn encode_audio_frame(event: &AudioOutputEvent) -> Vec<u8> {
    match event {
        AudioOutputEvent::Flush => vec![FRAME_FLUSH],
        AudioOutputEvent::PlayPcm {
            delay_ms,
            sample_rate,
            channels,
            label,
            pcm16_le,
        } => {
            let label_bytes = label.as_bytes();
            let label_len = label_bytes.len().min(u16::MAX as usize);
            let mut out = Vec::with_capacity(17 + label_len + pcm16_le.len());
            out.push(FRAME_PLAY_PCM);
            out.extend_from_slice(&delay_ms.to_be_bytes());
            out.extend_from_slice(&sample_rate.to_be_bytes());
            out.extend_from_slice(&channels.to_be_bytes());
            out.extend_from_slice(&(label_len as u16).to_be_bytes());
            out.extend_from_slice(&label_bytes[..label_len]);
            out.extend_from_slice(pcm16_le);
            out
        }
    }
}

/// Inverse of [`encode_audio_frame`], used in tests to verify wire framing.
pub fn decode_audio_frame(frame: &[u8]) -> Result<AudioOutputEvent, String> {
    let Some(&tag) = frame.first() else {
        return Err("empty audio frame".into());
    };
    match tag {
        FRAME_FLUSH => Ok(AudioOutputEvent::Flush),
        FRAME_PLAY_PCM => {
            if frame.len() < 17 {
                return Err(format!("truncated PlayPcm header ({} bytes)", frame.len()));
            }
            let delay_ms = u64::from_be_bytes(frame[1..9].try_into().unwrap());
            let sample_rate = u32::from_be_bytes(frame[9..13].try_into().unwrap());
            let channels = u16::from_be_bytes(frame[13..15].try_into().unwrap());
            let label_len = u16::from_be_bytes(frame[15..17].try_into().unwrap()) as usize;
            if frame.len() < 17 + label_len {
                return Err("truncated PlayPcm label".into());
            }
            let label = String::from_utf8(frame[17..17 + label_len].to_vec())
                .map_err(|e| format!("invalid UTF-8 audio label: {e}"))?;
            let pcm16_le = frame[17 + label_len..].to_vec();
            Ok(AudioOutputEvent::PlayPcm {
                delay_ms,
                sample_rate,
                channels,
                label,
                pcm16_le,
            })
        }
        other => Err(format!("unknown audio frame tag {other}")),
    }
}

// ── Deadline / staleness math (matches `kaijutsu-audio-runtime::audio_sched`) ──

/// Re-anchor `lead` against how old a stamped cue is on receipt.
/// Returns `None` if the cue is already stale beyond [`REF_STALE_MAX`].
pub fn backdated_lead(lead: Duration, epoch_ns: u64, now_epoch_ns: u64) -> Option<Duration> {
    let StampAge::Age(age) = stamp_age(epoch_ns, now_epoch_ns) else {
        return Some(lead);
    };
    let deficit = age.saturating_sub(lead);
    if deficit > REF_STALE_MAX {
        return None;
    }
    Some(lead.saturating_sub(age))
}

/// Anchor [`backdated_lead`] into the local monotonic `Instant` domain.
pub fn effective_deadline(
    now: Instant,
    lead: Duration,
    epoch_ns: u64,
    now_epoch_ns: u64,
) -> Option<Instant> {
    backdated_lead(lead, epoch_ns, now_epoch_ns).map(|d| now + d)
}

/// Stamped (`epoch_ns != 0`) CAS cues drop past `deadline + GRACE`; unstamped
/// cues (`kj play`) always fire.
pub fn should_fire_at(deadline: Instant, stamped: bool, now: Instant) -> bool {
    if !stamped {
        return true;
    }
    now.saturating_duration_since(deadline) <= GRACE
}

fn db_to_linear(gain_db: f64) -> f32 {
    10f64.powf(gain_db / 20.0) as f32
}

// ── Pure-Rust WAV/OGG decoder -> 48 kHz stereo i16 LE ────────────────────

/// Decode audio bytes (`audio/wav`, `audio/ogg`, etc.) into normalized 48 kHz
/// stereo 16-bit signed little-endian PCM, applying optional trim and gain.
pub fn decode_audio_to_pcm16(
    bytes: &[u8],
    mime: &str,
    src_offset: Option<Duration>,
    src_len: Option<Duration>,
    gain_db: f64,
) -> Result<DecodedAudio, String> {
    if bytes.is_empty() {
        return Err("empty audio payload".into());
    }

    let mut hint = Hint::new();
    match mime.to_ascii_lowercase().as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => {
            hint.with_extension("wav");
        }
        "audio/ogg" | "audio/vorbis" | "application/ogg" => {
            hint.with_extension("ogg");
        }
        _ => {
            if !mime.is_empty() {
                hint.mime_type(mime);
            }
        }
    }

    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("audio probe failed ({mime}): {e}"))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| format!("no audio track in {mime} payload"))?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let src_rate = codec_params.sample_rate.unwrap_or(OUTPUT_SAMPLE_RATE);
    if src_rate == 0 {
        return Err("audio track has 0 Hz sample rate".into());
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|e| format!("audio decoder init failed ({mime}): {e}"))?;

    let max_src_frames = MAX_DECODED_SECONDS.saturating_mul(src_rate as usize);
    let mut stereo_src: Vec<(f32, f32)> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(format!("audio demux error: {e}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(e) => return Err(format!("audio decode error: {e}")),
        };

        let spec = *decoded.spec();
        let ch = spec.channels.count();
        if ch == 0 {
            continue;
        }
        let frames = decoded.frames();
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        if buf.capacity() < frames * ch {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();
        let remaining = max_src_frames.saturating_sub(stereo_src.len());
        let take_frames = frames.min(remaining);
        stereo_src.reserve(take_frames);
        for f in 0..take_frames {
            let base = f * ch;
            let left = samples[base];
            let right = if ch > 1 { samples[base + 1] } else { left };
            stereo_src.push((left, right));
        }
        if stereo_src.len() >= max_src_frames {
            break;
        }
    }

    if stereo_src.is_empty() {
        return Err("decoded audio contained 0 samples".into());
    }

    // Apply clip source trim (`src_offset` + `src_len`) in source frames.
    let start_frame = src_offset
        .map(|d| (d.as_secs_f64() * src_rate as f64).round() as usize)
        .unwrap_or(0)
        .min(stereo_src.len());
    let end_frame = src_len
        .map(|d| {
            start_frame
                .saturating_add((d.as_secs_f64() * src_rate as f64).round() as usize)
                .min(stereo_src.len())
        })
        .unwrap_or(stereo_src.len());
    let trimmed = &stereo_src[start_frame..end_frame];
    if trimmed.is_empty() {
        return Err("audio clip trim range produced 0 samples".into());
    }

    // Linear resample to OUTPUT_SAMPLE_RATE (48 kHz) stereo and apply gain.
    let gain = if gain_db.abs() > 1e-6 {
        db_to_linear(gain_db)
    } else {
        1.0
    };

    let out_frames = if src_rate == OUTPUT_SAMPLE_RATE {
        trimmed.len()
    } else {
        ((trimmed.len() as f64 * OUTPUT_SAMPLE_RATE as f64) / src_rate as f64).ceil() as usize
    };
    let mut pcm16_le = Vec::with_capacity(out_frames * 4);
    let ratio = src_rate as f64 / OUTPUT_SAMPLE_RATE as f64;

    for i in 0..out_frames {
        let (l, r) = if src_rate == OUTPUT_SAMPLE_RATE {
            trimmed[i]
        } else {
            let pos = i as f64 * ratio;
            let idx = (pos.floor() as usize).min(trimmed.len() - 1);
            let next = (idx + 1).min(trimmed.len() - 1);
            let frac = (pos - idx as f64) as f32;
            let (l0, r0) = trimmed[idx];
            let (l1, r1) = trimmed[next];
            (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
        };
        let l_i16 = ((l * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let r_i16 = ((r * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16;
        pcm16_le.extend_from_slice(&l_i16.to_le_bytes());
        pcm16_le.extend_from_slice(&r_i16.to_le_bytes());
    }

    Ok(DecodedAudio {
        sample_rate: OUTPUT_SAMPLE_RATE,
        channels: OUTPUT_CHANNELS,
        pcm16_le,
    })
}

// ── Shared CAS resolver + MobileAudioController ──────────────────────────

struct AudioQueueState {
    queue: VecDeque<AudioOutputEvent>,
    closed: bool,
    last_label: Option<String>,
    last_error: Option<String>,
}

#[derive(Default)]
struct BeatTracker {
    phasor: Option<LocalBeat>,
    last_ref_at: Option<Instant>,
}

impl BeatTracker {
    fn observe(&mut self, beat_ref: BeatRef, now: Instant, now_epoch_ns: u64) {
        match beat_ref.disposition(now, now_epoch_ns) {
            RefDisposition::Fold(at) => {
                self.last_ref_at = Some(now);
                match &mut self.phasor {
                    Some(p) => {
                        let _ = p.observe(beat_ref, at);
                    }
                    None => {
                        self.phasor = Some(LocalBeat::new(beat_ref, at));
                    }
                }
            }
            RefDisposition::Touch => {
                self.last_ref_at = Some(now);
            }
            RefDisposition::Drop => {}
        }
    }

    fn reset(&mut self) {
        self.phasor = None;
        self.last_ref_at = None;
    }

    fn snapshot(&mut self, now: Instant) -> MobileBeatSnapshot {
        // Server emits `BeatSync` every 8 beats (`BEAT_SYNC_EVERY = 8`), which
        // exceeds `REF_STALE_MAX` (5 s) below 96 BPM. Allow 12 beats of
        // headroom (clamped to 5..20 s) before treating the transport as idle.
        let stale_limit = self
            .phasor
            .as_ref()
            .filter(|p| p.tempo_bps() > 0.0)
            .map(|p| Duration::from_secs_f64((12.0 / p.tempo_bps()).clamp(5.0, 20.0)))
            .unwrap_or(REF_STALE_MAX)
            .max(REF_STALE_MAX);
        if let Some(last) = self.last_ref_at
            && now.saturating_duration_since(last) > stale_limit
        {
            self.reset();
        }
        let Some(p) = &self.phasor else {
            return MobileBeatSnapshot::default();
        };
        let tempo_bps = p.tempo_bps();
        if tempo_bps <= 0.0 {
            return MobileBeatSnapshot::default();
        }
        MobileBeatSnapshot {
            active: true,
            beat: p.position(now),
            tempo_bps,
            bpm: tempo_bps * 60.0,
        }
    }
}

/// Shared audio monitor controller owned by [`crate::session::MobileSession`].
pub struct MobileAudioController {
    enabled: AtomicBool,
    cues_played: AtomicU64,
    cues_dropped_late: AtomicU64,
    cas_hits: AtomicU64,
    cas_misses: AtomicU64,
    output_latency_ms: AtomicU64,
    manual_nudge_ms: AtomicI64,
    display_hz: AtomicU32,
    underrun_count: AtomicU64,
    audio_route: Mutex<String>,
    latency_source: Mutex<String>,
    beat: Mutex<BeatTracker>,
    state: Mutex<AudioQueueState>,
    condvar: Condvar,
    ssh_config: SshConfig,
    cas_cache_dir: PathBuf,
    known_audio_hashes: Mutex<HashSet<String>>,
    resolver: Arc<AsyncMutex<Option<Arc<CasResolver<SftpClient>>>>>,
}

impl MobileAudioController {
    pub fn new(ssh_config: SshConfig, cas_cache_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(false),
            cues_played: AtomicU64::new(0),
            cues_dropped_late: AtomicU64::new(0),
            cas_hits: AtomicU64::new(0),
            cas_misses: AtomicU64::new(0),
            output_latency_ms: AtomicU64::new(40),
            manual_nudge_ms: AtomicI64::new(0),
            display_hz: AtomicU32::new(60),
            underrun_count: AtomicU64::new(0),
            audio_route: Mutex::new("speaker".to_string()),
            latency_source: Mutex::new("route_estimate".to_string()),
            beat: Mutex::new(BeatTracker::default()),
            state: Mutex::new(AudioQueueState {
                queue: VecDeque::new(),
                closed: false,
                last_label: None,
                last_error: None,
            }),
            condvar: Condvar::new(),
            ssh_config,
            cas_cache_dir,
            known_audio_hashes: Mutex::new(HashSet::new()),
            resolver: Arc::new(AsyncMutex::new(None)),
        })
    }

    pub fn observe_beat_sync(&self, beat_ref: BeatRef, now_epoch_ns: u64) {
        self.beat.lock().observe(beat_ref, Instant::now(), now_epoch_ns);
    }

    pub fn reset_beat(&self) {
        self.beat.lock().reset();
    }

    pub fn beat_snapshot(&self) -> MobileBeatSnapshot {
        self.beat.lock().snapshot(Instant::now())
    }

    pub fn output_latency_ms(&self) -> u64 {
        self.output_latency_ms.load(Ordering::Relaxed)
    }

    pub fn update_device_audio_metrics(
        &self,
        route: String,
        measured_latency_ms: u64,
        latency_source: String,
        manual_nudge_ms: i64,
        display_hz: u32,
        underrun_count: u64,
    ) {
        *self.audio_route.lock() = route;
        self.output_latency_ms
            .store(measured_latency_ms.min(600), Ordering::Relaxed);
        *self.latency_source.lock() = latency_source;
        self.manual_nudge_ms
            .store(manual_nudge_ms.clamp(-250, 250), Ordering::Relaxed);
        self.display_hz.store(display_hz.clamp(30, 240), Ordering::Relaxed);
        self.underrun_count.store(underrun_count, Ordering::Relaxed);
    }

    pub fn stand_telemetry(
        &self,
        clock: &KernelClockHandle,
        device: &str,
        mode: &str,
    ) -> MobileStandTelemetry {
        let clock_snap = clock.snapshot();
        let beat = self.beat_snapshot();
        let monitor_enabled = self.is_enabled();
        let measured_latency_ms = self.output_latency_ms.load(Ordering::Relaxed);
        let manual_nudge_ms = self.manual_nudge_ms.load(Ordering::Relaxed);
        let display_hz = self.display_hz.load(Ordering::Relaxed).max(30);
        let display_lat_ms = (1000.0 / display_hz as f64).round() as i64;
        let effective_visual_offset_ms = if monitor_enabled {
            measured_latency_ms as i64 - display_lat_ms + manual_nudge_ms
        } else {
            manual_nudge_ms - display_lat_ms
        };
        let st = self.state.lock();
        MobileStandTelemetry {
            v: 1,
            device: device.to_string(),
            mode: mode.to_string(),
            clock_offset_ms: clock_snap.offset_ns.map(|ns| ns as f64 / 1_000_000.0),
            clock_uncertainty_ms: clock_snap.uncertainty_ns.map(|ns| ns as f64 / 1_000_000.0),
            clock_samples: clock_snap.samples,
            clock_dialed_in: clock_snap.dialed_in,
            monitor_enabled,
            audio_route: self.audio_route.lock().clone(),
            measured_latency_ms,
            latency_source: self.latency_source.lock().clone(),
            manual_nudge_ms,
            display_hz,
            effective_visual_offset_ms,
            underrun_count: self.underrun_count.load(Ordering::Relaxed),
            cues_played: self.cues_played.load(Ordering::Relaxed),
            cues_dropped_late: self.cues_dropped_late.load(Ordering::Relaxed),
            last_cue_error: st.last_error.clone(),
            cas_hits: self.cas_hits.load(Ordering::Relaxed),
            cas_misses: self.cas_misses.load(Ordering::Relaxed),
            last_abc_engrave_ms: crate::media::last_abc_engrave_ms(),
            beat_active: beat.active,
            bpm: beat.bpm,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Arm or disarm live kernel cue monitoring. Disarming flushes any pending
    /// monitor audio immediately.
    pub fn set_enabled(&self, enabled: bool) {
        let prev = self.enabled.swap(enabled, Ordering::AcqRel);
        if prev && !enabled {
            self.push_flush();
        }
    }

    pub fn status(&self) -> MobileAudioStatus {
        let st = self.state.lock();
        MobileAudioStatus {
            enabled: self.is_enabled(),
            cues_played: self.cues_played.load(Ordering::Relaxed),
            cues_dropped_late: self.cues_dropped_late.load(Ordering::Relaxed),
            last_label: st.last_label.clone(),
            last_error: st.last_error.clone(),
        }
    }

    /// Enqueue a `Flush` event, discarding any older unplayed `PlayPcm` entries.
    pub fn push_flush(&self) {
        let mut st = self.state.lock();
        if st.closed {
            return;
        }
        st.queue.clear();
        st.queue.push_back(AudioOutputEvent::Flush);
        self.condvar.notify_one();
    }

    /// Enqueue a decoded `PlayPcm` event for Android to play.
    pub fn push_play(&self, delay_ms: u64, label: String, decoded: DecodedAudio) {
        let mut st = self.state.lock();
        if st.closed {
            return;
        }
        while st.queue.len() >= MAX_QUEUED_EVENTS {
            st.queue.pop_front();
        }
        st.last_label = Some(label.clone());
        st.last_error = None;
        self.cues_played.fetch_add(1, Ordering::Relaxed);
        st.queue.push_back(AudioOutputEvent::PlayPcm {
            delay_ms,
            sample_rate: decoded.sample_rate,
            channels: decoded.channels,
            label,
            pcm16_le: decoded.pcm16_le,
        });
        self.condvar.notify_one();
    }

    pub fn record_error(&self, err: String) {
        self.state.lock().last_error = Some(err);
    }

    pub fn record_dropped_late(&self) {
        self.cues_dropped_late.fetch_add(1, Ordering::Relaxed);
    }

    /// Block up to `timeout_ms` waiting for the next audio event.
    /// Returns `None` on timeout or after shutdown.
    pub fn poll_event(&self, timeout_ms: u64) -> Option<AudioOutputEvent> {
        let mut st = self.state.lock();
        if let Some(ev) = st.queue.pop_front() {
            return Some(ev);
        }
        if st.closed || timeout_ms == 0 {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some(ev);
            }
            if st.closed {
                return None;
            }
            if self.condvar.wait_until(&mut st, deadline).timed_out() {
                return st.queue.pop_front();
            }
        }
    }

    /// Wake any blocked poller and close the queue on session teardown.
    pub fn shutdown(&self) {
        self.enabled.store(false, Ordering::Release);
        let mut st = self.state.lock();
        st.closed = true;
        st.queue.clear();
        self.condvar.notify_all();
    }

    /// Drop any cached SFTP transport so the next resolve dials fresh (called on
    /// network handoff / reconnect).
    pub async fn reset_sftp_transport(&self) {
        let mut guard = self.resolver.lock().await;
        *guard = None;
    }

    /// Resolve a CAS hash from app-private cache first (works 100% offline /
    /// airplane mode without touching SSH/SFTP), falling back to lazy SFTP
    /// (single-flight + single redial on stale transport) on a cache miss.
    pub async fn resolve_cas_bytes(&self, hash: &ContentHash) -> Result<Vec<u8>, String> {
        let local_store = FileStore::read_only_at(&self.cas_cache_dir);
        if let Ok(Some(bytes)) = local_store.retrieve(hash) {
            // Self-verify cached bytes against the requested hash before trusting.
            if ContentHash::from_data(&bytes) == *hash {
                self.cas_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(bytes);
            }
        }

        let mut redialed = false;
        loop {
            let resolver = self
                .get_or_connect_resolver()
                .await
                .map_err(|e| format!("CAS SFTP connect failed: {e}"))?;
            let started = Instant::now();
            let outcome = match tokio::time::timeout(FETCH_TIMEOUT, resolver.resolve(hash)).await {
                Ok(inner) => inner,
                Err(_) => Err(SftpError::Protocol(format!(
                    "CAS resolve timed out after {FETCH_TIMEOUT:?}"
                ))),
            };
            match outcome {
                Ok((bytes, source)) => {
                    match source {
                        ResolveSource::Hit => {
                            self.cas_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        ResolveSource::Fetched => {
                            self.cas_misses.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    info!(
                        "android CAS resolved ({}) {} bytes in {}ms",
                        source.label(),
                        bytes.len(),
                        started.elapsed().as_millis()
                    );
                    return Ok(bytes);
                }
                Err(e) => {
                    let transport = matches!(e, SftpError::Ssh(_) | SftpError::Protocol(_));
                    if transport {
                        let mut guard = self.resolver.lock().await;
                        if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &resolver)) {
                            *guard = None;
                        }
                    }
                    if transport && !redialed {
                        redialed = true;
                        info!("android SFTP transport stale; redialing");
                        continue;
                    }
                    return Err(e.to_string());
                }
            }
        }
    }

    async fn get_or_connect_resolver(&self) -> Result<Arc<CasResolver<SftpClient>>, SftpError> {
        let mut guard = self.resolver.lock().await;
        if guard.is_none() {
            let _ = std::fs::create_dir_all(&self.cas_cache_dir);
            let sftp = SftpClient::connect(self.ssh_config.clone()).await?;
            let store = FileStore::new(CasConfig {
                base_path: self.cas_cache_dir.clone(),
                store_metadata: false,
                read_only: false,
            });
            *guard = Some(Arc::new(CasResolver::new(store, sftp)));
        }
        Ok(guard.as_ref().expect("resolver initialized").clone())
    }

    /// Explicitly fetch and decode a CAS audio object for tap-to-play in chat.
    /// Works regardless of whether live cue monitoring is armed.
    pub async fn fetch_cas_audio(&self, hash_str: &str, label: Option<&str>) -> Result<AudioOutputEvent, String> {
        let hash: ContentHash = hash_str
            .trim()
            .parse()
            .map_err(|e| format!("invalid CAS hash '{hash_str}': {e}"))?;
        let bytes = self.resolve_cas_bytes(&hash).await?;
        let mime = sniff_audio_mime(&bytes).to_string();
        let decoded = tokio::task::spawn_blocking(move || {
            decode_audio_to_pcm16(&bytes, &mime, None, None, 0.0)
        })
        .await
        .map_err(|e| format!("audio decode task panicked: {e}"))??;
        let display = label
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| hash_str.chars().take(8).collect());
        Ok(AudioOutputEvent::PlayPcm {
            delay_ms: 0,
            sample_rate: decoded.sample_rate,
            channels: decoded.channels,
            label: display,
            pcm16_le: decoded.pcm16_le,
        })
    }

    /// Record a CAS hash as audio so subsequent transcript projections emit an
    /// audio playback chip instead of attempting image decoding.
    pub fn mark_audio_hash(&self, hash: &str) {
        self.known_audio_hashes
            .lock()
            .insert(hash.trim().to_ascii_lowercase());
    }

    /// Check whether a 32-hex CAS hash is known to hold audio (from our
    /// in-memory set or by peeking the first 12 bytes in the local CAS cache).
    pub fn is_known_audio_hash(&self, hash_str: &str) -> bool {
        let lower = hash_str.trim().to_ascii_lowercase();
        if self.known_audio_hashes.lock().contains(&lower) {
            return true;
        }
        let Ok(hash) = ContentHash::from_str_checked(&lower) else {
            return false;
        };
        let obj_path = match FileStore::read_only_at(&self.cas_cache_dir).path(&hash) {
            Some(p) => p,
            None => return false,
        };
        if let Ok(mut f) = std::fs::File::open(obj_path) {
            use std::io::Read;
            let mut hdr = [0u8; 12];
            if let Ok(n) = f.read(&mut hdr)
                && is_audio_magic(&hdr[..n]).is_some()
            {
                self.known_audio_hashes.lock().insert(lower);
                return true;
            }
        }
        false
    }

    /// Populate the local app-private CAS cache after an upload so tapping
    /// Play on our own recorded clip is instant with zero extra SFTP fetch.
    pub fn cache_local_blob(&self, bytes: &[u8], mime: &str) -> Result<ContentHash, String> {
        let _ = std::fs::create_dir_all(&self.cas_cache_dir);
        let store = FileStore::new(CasConfig {
            base_path: self.cas_cache_dir.clone(),
            store_metadata: false,
            read_only: false,
        });
        let hash = store
            .store(bytes, mime)
            .map_err(|e| format!("local CAS cache store failed: {e}"))?;
        if mime.starts_with("audio/") {
            self.mark_audio_hash(&hash.to_string());
        }
        Ok(hash)
    }

    /// Stage bounded WAV bytes to `/tmp/kaijutsu-mobile-<uuid>.wav` over SFTP
    /// with `0o600` permissions. Caller MUST remove the staging file after
    /// `kj cas put` completes or fails.
    pub async fn stage_wav_to_tmp(&self, wav_bytes: &[u8]) -> Result<(String, ContentHash), String> {
        self.stage_bytes_to_tmp(wav_bytes, "wav").await
    }

    /// Stage bounded clip bytes (`wav` or `mid`) to `/tmp/kaijutsu-mobile-<uuid>.<ext>`
    /// over SFTP with `0o600` permissions.
    pub async fn stage_bytes_to_tmp(
        &self,
        bytes: &[u8],
        ext: &str,
    ) -> Result<(String, ContentHash), String> {
        if bytes.is_empty() || bytes.len() > MAX_CLIP_UPLOAD_BYTES {
            return Err(format!(
                "clip upload must be 1..={MAX_CLIP_UPLOAD_BYTES} bytes (got {})",
                bytes.len()
            ));
        }
        let safe_ext = match ext {
            "wav" => "wav",
            "mid" => "mid",
            other => return Err(format!("unsupported clip staging extension '{other}'")),
        };
        let hash = ContentHash::from_data(bytes);
        let staging_path = format!("/tmp/kaijutsu-mobile-{}.{safe_ext}", Uuid::now_v7());
        let ssh_config = self.ssh_config.clone();

        tokio::time::timeout(SFTP_UPLOAD_TIMEOUT, async {
            let mut ssh = SshClient::new(ssh_config);
            let channel = ssh
                .connect_subsystem(SSH_SFTP_SUBSYSTEM)
                .await
                .map_err(|e| format!("SFTP SSH connect failed: {e}"))?;
            let session = SftpSession::new(channel.into_stream())
                .await
                .map_err(|e| format!("SFTP session init failed: {e}"))?;
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(0o600);
            let mut file = session
                .open_with_flags_and_attributes(
                    &staging_path,
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                    attrs,
                )
                .await
                .map_err(|e| format!("SFTP open {staging_path} failed: {e}"))?;
            for chunk in bytes.chunks(SFTP_UPLOAD_CHUNK_BYTES) {
                file.write_all(chunk)
                    .await
                    .map_err(|e| format!("SFTP write failed: {e}"))?;
                file.flush()
                    .await
                    .map_err(|e| format!("SFTP flush failed: {e}"))?;
            }
            file.shutdown()
                .await
                .map_err(|e| format!("SFTP close failed: {e}"))?;
            drop(file);
            drop(session);
            drop(ssh);
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| format!("clip upload timed out after {SFTP_UPLOAD_TIMEOUT:?}"))??;

        Ok((staging_path, hash))
    }

    /// Best-effort removal of a staged `/tmp/kaijutsu-mobile-*.{wav,mid}` file over SFTP.
    pub async fn remove_tmp_file(&self, staging_path: &str) {
        if !staging_path.starts_with("/tmp/kaijutsu-mobile-")
            || (!staging_path.ends_with(".wav") && !staging_path.ends_with(".mid"))
        {
            return;
        }
        let ssh_config = self.ssh_config.clone();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            let mut ssh = SshClient::new(ssh_config);
            let Ok(channel) = ssh.connect_subsystem(SSH_SFTP_SUBSYSTEM).await else {
                return;
            };
            let Ok(session) = SftpSession::new(channel.into_stream()).await else {
                return;
            };
            let _ = session.remove_file(staging_path).await;
            drop(session);
            drop(ssh);
        })
        .await;
    }
}

/// Validated metadata extracted from a RIFF/WAVE clip before upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavClipInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub duration_ms: u64,
    pub byte_len: usize,
}

/// Validate a RIFF/WAVE PCM clip and compute its duration before staging it
/// to the kernel. Refuses empty, non-WAV, or oversized payloads loudly.
pub fn validate_wav_clip(bytes: &[u8]) -> Result<WavClipInfo, String> {
    if bytes.len() < 44 {
        return Err(format!("WAV clip too small ({} bytes)", bytes.len()));
    }
    if bytes.len() > MAX_CLIP_UPLOAD_BYTES {
        return Err(format!(
            "WAV clip exceeds maximum size ({} > {MAX_CLIP_UPLOAD_BYTES} bytes)",
            bytes.len()
        ));
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("payload is not a RIFF/WAVE audio file".into());
    }

    let mut pos = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut data_bytes = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(chunk_len).min(bytes.len());

        if chunk_id == b"fmt " && body_end - body_start >= 16 {
            let audio_fmt = u16::from_le_bytes(bytes[body_start..body_start + 2].try_into().unwrap());
            if audio_fmt != 1 && audio_fmt != 3 {
                return Err(format!("unsupported WAV format tag {audio_fmt} (expected PCM)"));
            }
            channels = u16::from_le_bytes(bytes[body_start + 2..body_start + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(bytes[body_start + 4..body_start + 8].try_into().unwrap());
            bits_per_sample =
                u16::from_le_bytes(bytes[body_start + 14..body_start + 16].try_into().unwrap());
        } else if chunk_id == b"data" {
            data_bytes = Some(body_end - body_start);
            break;
        }

        // RIFF chunks are padded to an even byte boundary.
        let padded = chunk_len + (chunk_len & 1);
        pos = match body_start.checked_add(padded) {
            Some(next) if next > pos => next,
            _ => break,
        };
    }

    if sample_rate == 0 || channels == 0 || bits_per_sample == 0 {
        return Err("WAV clip is missing a valid fmt chunk".into());
    }
    let data_len = data_bytes.ok_or_else(|| "WAV clip is missing a data chunk".to_string())?;
    if data_len == 0 {
        return Err("WAV clip has zero audio samples".into());
    }
    let bytes_per_sec =
        (sample_rate as u64) * (channels as u64) * ((bits_per_sample as u64) / 8).max(1);
    let duration_ms = ((data_len as u64) * 1000) / bytes_per_sec.max(1);

    Ok(WavClipInfo {
        sample_rate,
        channels,
        bits_per_sample,
        duration_ms,
        byte_len: bytes.len(),
    })
}

/// Detect audio MIME type from magic bytes so untyped `ContentType::Media`
/// blocks containing audio clips render as playable chips instead of failing
/// raster image decoding.
pub fn is_audio_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some("audio/wav")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        Some("audio/ogg")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"fLaC" {
        Some("audio/flac")
    } else if bytes.len() >= 3 && &bytes[0..3] == b"ID3" {
        Some("audio/mpeg")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"MThd" {
        Some("audio/midi")
    } else {
        None
    }
}

/// Detect WAV/OGG MIME from magic bytes for untyped CAS hash fetches.
pub fn sniff_audio_mime(bytes: &[u8]) -> &'static str {
    is_audio_magic(bytes).unwrap_or("audio/wav")
}

/// Spawn the background render-cue listener task on the session's Tokio runtime.
pub fn spawn_monitor_loop(
    rt: &tokio::runtime::Handle,
    actor: ActorHandle,
    controller: Arc<MobileAudioController>,
) -> tokio::task::JoinHandle<()> {
    rt.spawn(async move {
        let mut events = actor.subscribe_events();
        let clock = actor.clock_handle();
        loop {
            match events.recv().await {
                Ok(ServerEvent::BeatSync { beat_ref, .. }) => {
                    controller.observe_beat_sync(beat_ref, clock.now_ns());
                }
                Ok(ServerEvent::RenderCue { cue, .. }) => {
                    if cue.mime == RENDER_FLUSH_MIME {
                        controller.reset_beat();
                    }
                    if !controller.is_enabled() {
                        continue;
                    }
                    handle_render_cue(cue, clock.now_ns(), controller.clone());
                }
                Ok(ServerEvent::Reconnected) => {
                    controller.reset_beat();
                    let ctrl = controller.clone();
                    tokio::spawn(async move {
                        ctrl.reset_sftp_transport().await;
                    });
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!("android audio monitor lagged by {skipped} events");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
        }
    })
}

fn handle_render_cue(
    cue: RenderCue,
    now_epoch_ns: u64,
    controller: Arc<MobileAudioController>,
) {
    let now = Instant::now();

    if cue.mime == RENDER_FLUSH_MIME {
        controller.push_flush();
        return;
    }

    if cue.mime == PREPARE_MIME {
        if let CuePayload::Cas(hash) = cue.payload {
            tokio::spawn(async move {
                if let Err(e) = controller.resolve_cas_bytes(&hash).await {
                    warn!("android prepare warm failed ({hash}): {e}");
                }
            });
        }
        return;
    }

    if cue.mime == CLIP_MIME {
        let stamped = cue.epoch_ns != 0;
        let Some(deadline) = effective_deadline(now, cue.lead, cue.epoch_ns, now_epoch_ns) else {
            controller.record_dropped_late();
            return;
        };
        tokio::spawn(async move {
            resolve_and_play_clip(cue.payload, deadline, stamped, controller).await;
        });
        return;
    }

    if !cue.mime.starts_with("audio/") {
        return;
    }

    let stamped = cue.epoch_ns != 0;
    let play_now_fast = cue.lead.is_zero() && !stamped;
    let deadline = if play_now_fast {
        now
    } else {
        match effective_deadline(now, cue.lead, cue.epoch_ns, now_epoch_ns) {
            Some(d) => d,
            None => {
                controller.record_dropped_late();
                return;
            }
        }
    };

    tokio::spawn(async move {
        let (bytes, label) = match cue.payload {
            CuePayload::Inline(b) => (b, cue.mime.clone()),
            CuePayload::Cas(hash) => match controller.resolve_cas_bytes(&hash).await {
                Ok(b) => (b, format!("cas:{}", &hash.to_string()[..8])),
                Err(e) => {
                    controller.record_error(format!("CAS audio fetch failed: {e}"));
                    warn!("android CAS audio cue fetch failed ({hash}): {e}");
                    return;
                }
            },
        };
        if !controller.is_enabled() {
            return;
        }
        if !should_fire_at(deadline, stamped, Instant::now()) {
            controller.record_dropped_late();
            return;
        }
        let mime = cue.mime;
        let decoded = tokio::task::spawn_blocking(move || {
            decode_audio_to_pcm16(&bytes, &mime, None, None, 0.0)
        })
        .await;
        match decoded {
            Ok(Ok(pcm)) => {
                if !controller.is_enabled() {
                    return;
                }
                let now_after = Instant::now();
                if !should_fire_at(deadline, stamped, now_after) {
                    controller.record_dropped_late();
                    return;
                }
                let delay_ms = compute_compensated_delay_ms(
                    deadline,
                    now_after,
                    controller.output_latency_ms(),
                );
                controller.push_play(delay_ms, label, pcm);
            }
            Ok(Err(e)) => {
                controller.record_error(e.clone());
                warn!("android audio cue decode failed: {e}");
            }
            Err(e) => {
                controller.record_error(format!("decode panicked: {e}"));
            }
        }
    });
}

async fn resolve_and_play_clip(
    payload: CuePayload,
    deadline: Instant,
    stamped: bool,
    controller: Arc<MobileAudioController>,
) {
    let json_bytes = match payload {
        CuePayload::Inline(b) => b,
        CuePayload::Cas(hash) => match controller.resolve_cas_bytes(&hash).await {
            Ok(b) => b,
            Err(e) => {
                controller.record_error(format!("clip record fetch failed: {e}"));
                return;
            }
        },
    };
    let Ok(json_str) = std::str::from_utf8(&json_bytes) else {
        controller.record_error("clip record was not UTF-8".into());
        return;
    };
    let clip = match Clip::parse(json_str) {
        Ok(c) => c,
        Err(e) => {
            controller.record_error(format!("invalid clip record: {e}"));
            return;
        }
    };
    let bytes = match controller.resolve_cas_bytes(&clip.media).await {
        Ok(b) => b,
        Err(e) => {
            controller.record_error(format!("clip media fetch failed: {e}"));
            return;
        }
    };
    if !controller.is_enabled() {
        return;
    }
    if !should_fire_at(deadline, stamped, Instant::now()) {
        controller.record_dropped_late();
        return;
    }
    let src_offset = (clip.src_offset_ms != 0).then(|| Duration::from_millis(clip.src_offset_ms));
    let src_len = clip.src_len_ms.map(Duration::from_millis);
    let gain_db = clip.gain_db;
    let mime = clip.mime;
    let label = format!("clip:{}", &clip.media.to_string()[..8]);

    let decoded = tokio::task::spawn_blocking(move || {
        decode_audio_to_pcm16(&bytes, &mime, src_offset, src_len, gain_db)
    })
    .await;
    match decoded {
        Ok(Ok(pcm)) => {
            if !controller.is_enabled() {
                return;
            }
            let now_after = Instant::now();
            if !should_fire_at(deadline, stamped, now_after) {
                controller.record_dropped_late();
                return;
            }
            let delay_ms = compute_compensated_delay_ms(
                deadline,
                now_after,
                controller.output_latency_ms(),
            );
            controller.push_play(delay_ms, label, pcm);
        }
        Ok(Err(e)) => {
            controller.record_error(e.clone());
            warn!("android clip decode failed: {e}");
        }
        Err(e) => {
            controller.record_error(format!("clip decode panicked: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthesize a valid mono 16-bit PCM WAV file for testing.
    pub(crate) fn synth_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        out.extend_from_slice(&1u16.to_le_bytes()); // 1 channel
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_16khz_mono_wav_to_48khz_stereo_with_trim_and_gain() {
        // 1600 samples at 16 kHz = 100 ms of steady half-scale signal.
        let samples = vec![16384i16; 1600];
        let wav = synth_mono_wav(16_000, &samples);

        let full = decode_audio_to_pcm16(&wav, "audio/wav", None, None, 0.0).expect("decode full");
        assert_eq!(full.sample_rate, OUTPUT_SAMPLE_RATE);
        assert_eq!(full.channels, 2);
        // 100 ms @ 48 kHz = 4800 frames * 4 bytes/frame = 19200 bytes.
        assert_eq!(full.pcm16_le.len(), 4800 * 4);
        let first_l = i16::from_le_bytes([full.pcm16_le[0], full.pcm16_le[1]]);
        let first_r = i16::from_le_bytes([full.pcm16_le[2], full.pcm16_le[3]]);
        assert_eq!(first_l, first_r);
        assert!((first_l - 16384).abs() <= 4, "expected ~16384, got {first_l}");

        // Trim to 50 ms and apply -6 dB gain (~half amplitude).
        let trimmed = decode_audio_to_pcm16(
            &wav,
            "audio/wav",
            Some(Duration::from_millis(25)),
            Some(Duration::from_millis(50)),
            -6.0206,
        )
        .expect("decode trimmed");
        assert_eq!(trimmed.pcm16_le.len(), 2400 * 4);
        let att_l = i16::from_le_bytes([trimmed.pcm16_le[0], trimmed.pcm16_le[1]]);
        assert!((att_l - 8192).abs() <= 20, "expected ~8192 at -6 dB, got {att_l}");
    }

    #[test]
    fn binary_frame_roundtrips_play_and_flush() {
        let play = AudioOutputEvent::PlayPcm {
            delay_ms: 42,
            sample_rate: 48_000,
            channels: 2,
            label: "clip:abcdef12".into(),
            pcm16_le: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        let encoded = encode_audio_frame(&play);
        assert_eq!(decode_audio_frame(&encoded).unwrap(), play);

        let flush_bytes = encode_audio_frame(&AudioOutputEvent::Flush);
        assert_eq!(flush_bytes, vec![FRAME_FLUSH]);
        assert_eq!(
            decode_audio_frame(&flush_bytes).unwrap(),
            AudioOutputEvent::Flush
        );
    }

    #[test]
    fn stale_stamped_cue_is_rejected_and_unstamped_passes() {
        let now_ns = 10_000_000_000u64;
        // Unstamped cue honors lead verbatim.
        assert_eq!(
            backdated_lead(Duration::from_millis(250), 0, now_ns),
            Some(Duration::from_millis(250))
        );
        // Slightly aged cue subtracts age from lead.
        assert_eq!(
            backdated_lead(Duration::from_millis(250), now_ns - 100_000_000, now_ns),
            Some(Duration::from_millis(150))
        );
        // Cue aged way past REF_STALE_MAX drops loudly.
        let way_old = now_ns.saturating_sub((REF_STALE_MAX + Duration::from_secs(1)).as_nanos() as u64);
        assert_eq!(backdated_lead(Duration::from_millis(50), way_old, now_ns), None);

        let now = Instant::now();
        assert!(should_fire_at(now - Duration::from_millis(50), true, now));
        assert!(!should_fire_at(now - Duration::from_millis(250), true, now));
        // Unstamped always fires.
        assert!(should_fire_at(now - Duration::from_secs(5), false, now));
    }

    #[test]
    fn audio_latency_backdates_future_cues_without_underflowing() {
        let now = Instant::now();
        // 250 ms lead with 40 ms speaker latency -> schedule 210 ms from now.
        assert_eq!(
            compute_compensated_delay_ms(now + Duration::from_millis(250), now, 40),
            210
        );
        // 120 ms lead with 190 ms Bluetooth latency -> fire immediately (0 ms).
        assert_eq!(
            compute_compensated_delay_ms(now + Duration::from_millis(120), now, 190),
            0
        );
    }

    #[test]
    fn beat_tracker_folds_tracks_bpm_and_resets_on_stale_or_flush() {
        let mut tracker = BeatTracker::default();
        let t0 = Instant::now();
        tracker.observe(BeatRef::new(4.0, 2.0), t0, 0);
        let snap0 = tracker.snapshot(t0);
        assert!(snap0.active);
        assert!((snap0.bpm - 120.0).abs() < 0.01);
        assert!((snap0.beat - 4.0).abs() < 0.01);

        // 500 ms later at 2 bps -> beat 5.0.
        let snap1 = tracker.snapshot(t0 + Duration::from_millis(500));
        assert!(snap1.active);
        assert!((snap1.beat - 5.0).abs() < 0.05);

        // At 120 BPM (2 bps), 12 beats = 6 s stale window; after 7 s silence it deactivates.
        let stale = tracker.snapshot(t0 + Duration::from_secs(7));
        assert!(!stale.active);

        // At 80 BPM (8-beat BeatSync cadence = 6.0 s), tracker must stay active past 5.5 s.
        let mut slow = BeatTracker::default();
        slow.observe(BeatRef::new(0.0, 80.0 / 60.0), t0, 0);
        assert!(
            slow.snapshot(t0 + Duration::from_millis(5500)).active,
            "80 BPM track must not drop beat dots between 8-beat BeatSync updates"
        );
        // Still deactivates after > 12 beats (~9 s).
        assert!(!slow.snapshot(t0 + Duration::from_secs(10)).active);
    }

    #[test]
    fn validate_wav_clip_checks_header_duration_and_audio_magic() {
        let wav = synth_mono_wav(16_000, &vec![1000i16; 16_000]);
        let info = validate_wav_clip(&wav).expect("valid 1s 16kHz mono wav");
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.duration_ms, 1_000);
        assert_eq!(is_audio_magic(&wav), Some("audio/wav"));
        assert_eq!(is_audio_magic(b"OggS\x00\x02"), Some("audio/ogg"));
        assert_eq!(is_audio_magic(b"\x89PNG\r\n\x1a\nxxxx"), None);

        assert!(validate_wav_clip(b"not a wav").is_err());
        assert!(validate_wav_clip(&synth_mono_wav(16_000, &[])).is_err());
    }

    #[tokio::test]
    async fn resolve_cas_bytes_hits_local_cache_offline_without_dialing_sftp() {
        let temp = tempfile::tempdir().expect("tempdir");
        let kp = crate::identity::generate_ed25519_keypair("offline-test").expect("keypair");
        let ssh_config = SshConfig {
            host: "127.0.0.1".into(),
            port: 1, // unreachable — must never be dialed for a local cache hit
            username: "amy".into(),
            key_source: kaijutsu_client::KeySource::from_openssh_str(&kp.private_key_openssh, None)
                .expect("key source"),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let ctrl = MobileAudioController::new(ssh_config, temp.path().join("cas"));
        let wav = synth_mono_wav(16_000, &vec![5_000i16; 800]);
        let hash = ctrl
            .cache_local_blob(&wav, "audio/wav")
            .expect("seed local cache");

        let resolved = ctrl
            .resolve_cas_bytes(&hash)
            .await
            .expect("cached CAS blob must resolve offline without SSH");
        assert_eq!(resolved, wav);
        assert_eq!(ctrl.cas_hits.load(Ordering::Relaxed), 1);
    }
}
