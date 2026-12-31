//! Live mobile session wrapping `kaijutsu_client::ActorHandle`.
//!
//! Owns the Tokio runtime, SSH connection lifecycle (`suspend`/`resume`/
//! `reconnect_now`), context transcript projection, reconciliation-by-identity
//! after a mid-send disconnect, rotation detection (never silently retargeting),
//! and ledger actions.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use kaijutsu_client::{
    ActorHandle, CallError, ConnectionStatus, HostKeyPolicy, KeySource, SshConfig,
    spawn_actor_thread,
};
use kaijutsu_types::{
    AskFilter, AskVerdict, BlockId, BlockKind, BlockQuery, BlockSnapshot, ContentType, ContextId,
    PrincipalId, Remember, RememberScope, Role, Status, SurfaceCommandReply, SurfaceState,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::audio::{
    AudioOutputEvent, MobileAudioController, MobileAudioStatus, MobileBeatSnapshot,
    MobileStandTelemetry, is_audio_magic, spawn_monitor_loop, validate_wav_clip,
};
use crate::media::{
    detect_image_format, encode_media_audio_frame, encode_media_bytes_frame, encode_media_error_frame,
};
use crate::projection::{
    FreshReplyTracker, MobileAskDetail, MobileAskRow, MobileBlock, MobileContextSummary,
    MobileTranscriptProjector, project_ask_detail, project_ask_summary, project_contexts,
};
use crate::surface::{IncomingSurfaceCommand, MobileSurfaceController, spawn_surface_thread};
use crate::transcript_mirror::{MirrorPoll, TranscriptMirror};

fn default_ssh_port() -> u16 {
    2222
}

/// Connection configuration passed from Android to Rust.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MobileConnectConfig {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub username: String,
    /// OpenSSH private key PEM decrypted from Android Keystore in memory.
    pub private_key_openssh: String,
    /// Optional app-private `known_hosts` path for TOFU verification.
    pub known_hosts_path: Option<String>,
    /// Optional app-private directory for caching CAS media blobs (e.g. `cacheDir/cas`).
    #[serde(default)]
    pub cas_cache_dir: Option<String>,
    /// Optional pinned server `SHA256:...` fingerprint (takes precedence over
    /// `known_hosts_path` when set).
    pub pinned_fingerprint: Option<String>,
    /// Testing only: accept any host key.
    #[serde(default)]
    pub insecure: bool,
    /// Optional stable device instance ID reported on `kaijutsu-surface`.
    #[serde(default)]
    pub surface_instance: Option<String>,
    /// Optional human-readable device label reported on `kaijutsu-surface`.
    #[serde(default)]
    pub surface_label: Option<String>,
}

impl MobileConnectConfig {
    pub fn to_ssh_config(&self) -> Result<SshConfig, String> {
        let key_source = KeySource::from_openssh_str(&self.private_key_openssh, None)
            .map_err(|e| e.to_string())?;
        let pinned = self
            .pinned_fingerprint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if self.insecure && pinned.is_some() {
            return Err("cannot combine insecure=true with pinned_fingerprint".into());
        }
        let host_key_policy = if self.insecure {
            HostKeyPolicy::AcceptAny
        } else if let Some(fp) = pinned {
            HostKeyPolicy::PinnedFingerprint(fp.to_string())
        } else if let Some(path) = self
            .known_hosts_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            HostKeyPolicy::KnownHostsFile(PathBuf::from(path))
        } else {
            HostKeyPolicy::DefaultKnownHosts
        };
        Ok(SshConfig {
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            key_source,
            host_key_policy,
        })
    }
}

/// Serializable connection status for Android UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MobileConnectionState {
    Idle,
    Connecting { attempt: u32 },
    Connected {
        kernel_id: String,
        context_id: Option<String>,
        principal_name: Option<String>,
    },
    Closing { cause: String },
    Cooldown {
        next_attempt: u32,
        until_ms: u64,
        last_error: String,
    },
    Suspended,
    Terminal { reason: String },
}

/// Projected transcript snapshot for one context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileTranscriptSnapshot {
    pub context_id: String,
    pub blocks: Vec<MobileBlock>,
    /// Fresh settled public assistant replies (`(block_id, text)`) that arrived
    /// since the previous snapshot and have never been spoken.
    pub fresh_public_replies: Vec<FreshReply>,
    /// Echo only after applying this snapshot to the current view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshReply {
    pub block_id: String,
    pub text: String,
}

/// Outcome of an explicit message send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SendOutcome {
    /// Kernel acknowledged the authored block.
    Sent { block_id: String },
    /// Transport dropped or timed out before acknowledgment. Do NOT resend
    /// blindly; call `reconcile_pending(pending_id)` after reconnecting.
    OutcomeUnknown { pending_id: String, reason: String },
    /// Target context was archived/rotated; show successor before retrying.
    DestinationRotated {
        old_context_id: String,
        successor_id: Option<String>,
        successor_label: Option<String>,
    },
    /// Kernel explicitly rejected the send (never persisted).
    Rejected { message: String },
}

/// Outcome of reconciling an ambiguous pending submission after reconnect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReconcileOutcome {
    /// Found the authored block in the kernel log — already landed!
    ConfirmedSent { block_id: String },
    /// Confirmed absent in the kernel log — safe for the person to retry.
    NotFound { can_retry: bool },
    /// Context rotated while offline — show successor before retrying.
    DestinationRotated {
        old_context_id: String,
        successor_id: Option<String>,
        successor_label: Option<String>,
    },
    /// Still unable to reach the kernel to verify.
    StillOffline { reason: String },
}

/// Result of explicitly uploading a locally recorded WAV audio clip into kernel
/// CAS and attaching it as a multimodal `(Role::Asset, BlockKind::Text,
/// ContentType::Media)` block in the active context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedAudioClip {
    pub hash: String,
    pub asset_block_id: String,
    pub duration_ms: u64,
    pub bytes: usize,
    /// Present only when `trigger_turn == true` (Send); `None` when saving the
    /// clip to the context (`Attach`) without starting a model turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_outcome: Option<SendOutcome>,
}

/// Result of explicitly uploading a locally selected image into kernel CAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadedImageClip {
    pub hash: String,
    pub asset_block_id: String,
    pub mime: String,
    pub bytes: usize,
    /// Present only when `trigger_turn == true` (Send); `None` when saving to
    /// kernel CAS (`Save`) without authoring a block or starting a model turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_outcome: Option<SendOutcome>,
}

/// Result of a Quick `kj` command execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileKjResult {
    pub ok: bool,
    pub message: String,
}

/// Ledger decision parameters from the authenticated in-app Ledger UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileAskAction {
    AllowOnce,
    AllowAlways,
    AllowForCharacter,
    AllowForCharacterFamily,
    Deny,
}

#[derive(Debug, Clone)]
struct PendingSubmission {
    context_id: ContextId,
    text: String,
    baseline_block_ids: HashSet<BlockId>,
    baseline_known: bool,
    author: Option<PrincipalId>,
}

#[derive(Clone, PartialEq, Eq)]
struct TranscriptStamp {
    token: String,
    context: ContextId,
    epoch: u64,
    unknown_media: Vec<String>,
}

struct ActiveTranscript {
    context: ContextId,
    epoch: u64,
    source: TranscriptSource,
}

enum TranscriptSource {
    Mirror(TranscriptMirror),
    // Held-drift visibility can change without a document version bump.
    Direct,
}

#[derive(Clone, Copy)]
enum TranscriptRead<'a> {
    Forced { reset_speech_baseline: bool },
    Periodic { applied_token: Option<&'a str> },
}

struct CachedTranscript {
    epoch: u64,
    version: u64,
    revision: u64,
    blocks: Vec<BlockSnapshot>,
}

struct SessionInner {
    me: Option<(PrincipalId, String)>,
    projectors: HashMap<ContextId, MobileTranscriptProjector>,
    reply_trackers: HashMap<ContextId, (u64, FreshReplyTracker)>,
    cached_transcripts: HashMap<ContextId, CachedTranscript>,
    transcript_stamp: Option<TranscriptStamp>,
    active_transcript: Option<ActiveTranscript>,
    transcript_generation: u64,
    pending: HashMap<String, PendingSubmission>,
}

impl Default for SessionInner {
    fn default() -> Self {
        Self {
            me: None,
            projectors: HashMap::new(),
            reply_trackers: HashMap::new(),
            cached_transcripts: HashMap::new(),
            transcript_stamp: None,
            active_transcript: None,
            transcript_generation: 0,
            pending: HashMap::new(),
        }
    }
}

impl SessionInner {
    fn invalidate_transcript(&mut self) {
        self.transcript_generation += 1;
        self.transcript_stamp = None;
        self.active_transcript = None;
    }

    fn transcript_revision(&self, context: ContextId) -> u64 {
        self.cached_transcripts.get(&context).map_or(0, |cached| cached.revision)
    }

    /// Commit against the cache revision observed before the RPC. A server
    /// version can go backwards; it cannot order competing client reads.
    fn commit_transcript(
        &mut self,
        context: ContextId,
        expected_revision: u64,
        epoch: u64,
        version: u64,
        blocks: Vec<BlockSnapshot>,
    ) -> Result<bool, String> {
        if self.transcript_revision(context) != expected_revision {
            return Err("another transcript snapshot already arrived".into());
        }
        let recovered = self.cached_transcripts.get(&context).is_some_and(|cached| {
            cached.epoch == epoch && version < cached.version
        });
        self.cached_transcripts.insert(context, CachedTranscript {
            epoch, version, revision: expected_revision + 1, blocks,
        });
        self.transcript_stamp = None;
        Ok(recovered)
    }
}

/// Thread-safe mobile session owned by the Android process.
pub struct MobileSession {
    rt: tokio::runtime::Runtime,
    actor: ActorHandle,
    inner: Arc<Mutex<SessionInner>>,
    // Serialize display operations without holding SessionInner across RPCs.
    transcript_call: Mutex<()>,
    audio: Arc<MobileAudioController>,
    audio_task: tokio::task::JoinHandle<()>,
    surface: Arc<MobileSurfaceController>,
    _surface_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MobileSession {
    fn drop(&mut self) {
        self.inner.lock().invalidate_transcript();
        self.surface.shutdown();
        self.audio.shutdown();
        self.audio_task.abort();
    }
}

impl MobileSession {
    /// Spawn the background SSH/RPC actor and return a handle immediately.
    pub fn connect(config: MobileConnectConfig) -> Result<Self, String> {
        let ssh_config = config.to_ssh_config()?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("kaijutsu-mobile")
            .build()
            .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
        let instance = format!("android-{}", Uuid::now_v7());
        let actor = spawn_actor_thread(ssh_config.clone(), None, instance.clone(), false)
            .map_err(|e| format!("failed to spawn rpc actor thread: {e}"))?;
        let cas_cache_dir = config
            .cas_cache_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("kaijutsu-android-cas"));
        let audio = MobileAudioController::new(ssh_config.clone(), cas_cache_dir);
        let audio_task = spawn_monitor_loop(rt.handle(), actor.clone(), audio.clone());
        let surface = MobileSurfaceController::new(SurfaceState::default());
        let surface_instance = config
            .surface_instance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(instance);
        let surface_label = config
            .surface_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Android".to_string());
        let surface_thread =
            spawn_surface_thread(ssh_config, surface_instance, surface_label, surface.clone()).ok();
        Ok(Self {
            rt,
            actor,
            inner: Arc::new(Mutex::new(SessionInner::default())),
            transcript_call: Mutex::new(()),
            audio,
            audio_task,
            surface,
            _surface_thread: surface_thread,
        })
    }

    pub fn update_surface_state(&self, state: SurfaceState) {
        self.surface.update_state(state);
    }

    pub fn set_surface_aliases(&self, aliases: Vec<String>) {
        self.surface.set_aliases(aliases);
    }

    pub fn poll_surface_command(&self, timeout_ms: u64) -> Option<IncomingSurfaceCommand> {
        self.surface.poll_command(timeout_ms)
    }

    pub fn reply_surface_command(&self, cue_id: &str, reply: SurfaceCommandReply) -> bool {
        self.surface.reply_command(cue_id, reply)
    }

    /// Current connection status snapshot (non-blocking).
    pub fn connection_state(&self) -> MobileConnectionState {
        let status = self.actor.current_status();
        let principal_name = {
            let mut inner = self.inner.lock();
            if !matches!(&status, ConnectionStatus::Connected { .. })
                || inner.active_transcript.as_ref().is_some_and(|active| active.epoch != self.actor.connection_epoch())
            {
                inner.invalidate_transcript();
            }
            inner.me.as_ref().map(|(_, n)| n.clone())
        };
        match status {
            ConnectionStatus::Idle => MobileConnectionState::Idle,
            ConnectionStatus::Connecting { attempt } => {
                MobileConnectionState::Connecting { attempt }
            }
            ConnectionStatus::Connected {
                kernel_id,
                context_id,
                ..
            } => MobileConnectionState::Connected {
                kernel_id: kernel_id.to_string(),
                context_id: context_id.map(|id| id.to_string()),
                principal_name,
            },
            ConnectionStatus::Closing { cause } => MobileConnectionState::Closing { cause },
            ConnectionStatus::Cooldown {
                next_attempt,
                until_ms,
                last_error,
            } => MobileConnectionState::Cooldown {
                next_attempt,
                until_ms,
                last_error,
            },
            ConnectionStatus::Suspended => MobileConnectionState::Suspended,
            ConnectionStatus::Terminal { reason } => MobileConnectionState::Terminal { reason },
        }
    }

    /// Wait up to `timeout_ms` for the actor to reach `Connected` or `Terminal`.
    pub fn wait_connected(&self, timeout_ms: u64) -> Result<MobileConnectionState, String> {
        let mut watch = self.actor.watch_status();
        let actor = self.actor.clone();
        let inner = self.inner.clone();
        self.rt.block_on(async move {
            let res = tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms),
                watch.wait_for(|s| {
                    matches!(
                        s,
                        ConnectionStatus::Connected { .. } | ConnectionStatus::Terminal { .. }
                    )
                }),
            )
            .await;
            match res {
                Ok(Ok(_)) => {
                    if matches!(actor.current_status(), ConnectionStatus::Connected { .. })
                        && let Ok(id) = actor.whoami().await
                    {
                        inner.lock().me = Some((id.principal_id, id.display_name));
                    }
                    Ok(())
                }
                Ok(Err(_)) => Err("actor status channel closed".to_string()),
                Err(_) => Err(format!("timed out after {timeout_ms}ms waiting for connection")),
            }
        })?;
        Ok(self.connection_state())
    }

    /// Park the SSH connection cleanly when Android backgrounds the app.
    pub fn suspend(&self) -> Result<(), String> {
        self.inner.lock().invalidate_transcript();
        self.surface.set_suspended(true);
        self.audio.push_flush();
        let result = self.rt.block_on(self.actor.suspend()).map_err(|e| e.to_string());
        self.inner.lock().invalidate_transcript();
        result
    }

    /// Arm or disarm live kernel audio cue monitoring (defaults to off).
    pub fn set_audio_monitor_enabled(&self, enabled: bool) {
        self.audio.set_enabled(enabled);
    }

    /// Snapshot live audio monitor state & counters.
    pub fn audio_monitor_status(&self) -> MobileAudioStatus {
        self.audio.status()
    }

    /// Current live `BeatSync` phasor state (evaluated at call time).
    pub fn beat_state(&self) -> MobileBeatSnapshot {
        self.audio.beat_snapshot()
    }

    /// Report live Android audio hardware metrics (`AudioTrack.getTimestamp`,
    /// route, manual A/V nudge, display refresh, underruns) for cue back-dating
    /// and coordinator telemetry.
    pub fn update_audio_telemetry(
        &self,
        route: String,
        measured_latency_ms: u64,
        latency_source: String,
        manual_nudge_ms: i64,
        display_hz: u32,
        underrun_count: u64,
    ) {
        self.audio.update_device_audio_metrics(
            route,
            measured_latency_ms,
            latency_source,
            manual_nudge_ms,
            display_hz,
            underrun_count,
        );
    }

    /// Snapshot content-free Stand Mode telemetry (clock + audio + CAS + beat).
    pub fn stand_telemetry(&self, device: &str, mode: &str) -> MobileStandTelemetry {
        let clock = self.actor.clock_handle();
        self.audio.stand_telemetry(&clock, device, mode)
    }

    /// Wait up to `timeout_ms` for the next decoded audio event (`PlayPcm` or `Flush`).
    pub fn poll_audio_event(&self, timeout_ms: u64) -> Option<AudioOutputEvent> {
        self.audio.poll_event(timeout_ms)
    }

    /// Fetch and decode a CAS audio clip on demand (works even when live monitor is off).
    pub fn fetch_cas_audio(
        &self,
        hash: &str,
        label: Option<&str>,
    ) -> Result<AudioOutputEvent, String> {
        let audio = self.audio.clone();
        let hash = hash.to_string();
        let label = label.map(ToString::to_string);
        self.rt
            .block_on(async move { audio.fetch_cas_audio(&hash, label.as_deref()).await })
    }

    /// Fetch raw CAS bytes (e.g. PNG/JPEG/WebP image blobs) using the shared
    /// lazy SFTP `CasResolver` and app-private cache.
    pub fn fetch_cas_bytes(&self, hash_str: &str) -> Result<Vec<u8>, String> {
        let hash: kaijutsu_cas::ContentHash = hash_str
            .trim()
            .parse()
            .map_err(|e| format!("invalid CAS hash '{hash_str}': {e}"))?;
        let audio = self.audio.clone();
        self.rt
            .block_on(async move { audio.resolve_cas_bytes(&hash).await })
    }

    /// Fetch a CAS media object and encode a binary JNI frame:
    /// - `MEDIA_FRAME_AUDIO` (`2`) if magic bytes identify WAV/OGG/FLAC/MP3 audio
    ///   (also marks the hash as known audio for subsequent projections).
    /// - `MEDIA_FRAME_BYTES` (`1`) for raster images (PNG/JPEG/WebP/GIF).
    /// - `MEDIA_FRAME_ERROR` (`0`) on resolution failure.
    pub fn fetch_cas_media_frame(&self, hash_str: &str) -> Vec<u8> {
        match self.fetch_cas_bytes(hash_str) {
            Ok(bytes) => {
                if let Some(mime) = is_audio_magic(&bytes) {
                    self.audio.mark_audio_hash(hash_str);
                    encode_media_audio_frame(mime)
                } else {
                    encode_media_bytes_frame(&bytes)
                }
            }
            Err(err) => encode_media_error_frame(&err),
        }
    }

    /// Explicitly upload a locally recorded RIFF/WAVE clip into kernel CAS.
    ///
    /// When `trigger_turn` is `true` (**Send**), also authors a `(Role::Asset,
    /// BlockKind::Text, ContentType::Media)` block in the target context and
    /// submits the accompanying user prompt (`caption`, or a concise
    /// `[Audio clip · X.Xs]` note) so multimodal models hydrate it as `audio/wav`.
    ///
    /// When `trigger_turn` is `false` (**Save**), stores the clip durably in
    /// kernel CAS and local cache WITHOUT authoring any block into the target
    /// conversation context — guaranteeing a saved clip can never leak into
    /// later model hydration.
    pub fn upload_audio_clip(
        &self,
        context_id_str: &str,
        wav_bytes: &[u8],
        caption: Option<&str>,
        trigger_turn: bool,
    ) -> Result<UploadedAudioClip, String> {
        let info = validate_wav_clip(wav_bytes)?;
        let context_id = parse_context_id(context_id_str)?;

        // Never silently upload into an archived/rotated context, and locate
        // the operator root console so `kj cas put` (which requires `operator`)
        // works even when targeting a companion/musician context like `astra`.
        let contexts = self.rt.block_on(self.actor.list_contexts()).ok();
        if let Some(ref ctxs) = contexts
            && let Some((succ_id, succ_label)) = detect_rotation(ctxs, context_id)
        {
            let target = succ_label
                .or_else(|| succ_id.map(|id| id.short()))
                .unwrap_or_else(|| "successor".into());
            return Err(format!(
                "context rotated → {target}; switch to the live context before sending audio"
            ));
        }
        let cas_exec_context_id = contexts
            .as_ref()
            .and_then(|ctxs| ctxs.iter().find(|c| c.is_root_console && !c.archived))
            .map(|c| c.id)
            .unwrap_or(context_id);
        let principal_id = self
            .ensure_principal()
            .ok_or_else(|| "authenticated principal unknown".to_string())?;

        // 1. Stage bounded WAV to `/tmp/kaijutsu-mobile-<uuid>.wav` over SFTP.
        let audio = self.audio.clone();
        let (staging_path, expected_hash) = self
            .rt
            .block_on(async move { audio.stage_wav_to_tmp(wav_bytes).await })?;

        // 2. Ingest into kernel CAS as `audio/wav`, ALWAYS cleaning up `/tmp` afterwards.
        let cas_res = self.rt.block_on(self.actor.execute_kj(
            cas_exec_context_id,
            vec!["cas".into(), "put".into(), staging_path.clone()],
        ));
        let audio_cleanup = self.audio.clone();
        let cleanup_path = staging_path.clone();
        self.rt
            .block_on(async move { audio_cleanup.remove_tmp_file(&cleanup_path).await });

        let cas_out = cas_res.map_err(|e| format!("kj cas put transport failed: {e}"))?;
        if cas_out.exit_code != 0 {
            let msg = if !cas_out.stderr.trim().is_empty() {
                cas_out.stderr.trim().to_string()
            } else {
                cas_out.stdout.trim().to_string()
            };
            return Err(format!("kj cas put failed: {msg}"));
        }
        let server_hash_str = cas_out.stdout.trim().to_ascii_lowercase();
        let expected_str = expected_hash.to_string();
        if server_hash_str != expected_str {
            return Err(format!(
                "CAS hash mismatch after upload (expected {expected_str}, server returned {server_hash_str})"
            ));
        }

        // 3. Populate local app-private CAS cache + audio hash index for instant replay.
        let _ = self.audio.cache_local_blob(wav_bytes, "audio/wav");

        // 4. Only attach to the target conversation context and start a turn on
        //    explicit **Send** (`trigger_turn == true`). On **Save**
        //    (`trigger_turn == false`), keeping the clip in kernel CAS without
        //    authoring a `Role::Asset` block in `context_id` guarantees it can
        //    never be hydrated into a later model request on that context.
        let (asset_block_id, send_outcome) = if trigger_turn {
            let mut req = kaijutsu_client::AuthorBlock::text(
                context_id,
                principal_id,
                Role::Asset,
                expected_str.clone(),
            );
            req.content_type = Some("audio/wav".to_string());
            let block_id = self
                .rt
                .block_on(self.actor.author_block(req))
                .map_err(|e| format!("authorBlock audio asset failed: {e}"))?
                .to_key();

            let prompt_text = caption
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let secs = (info.duration_ms as f64) / 1000.0;
                    format!("[Audio clip · {secs:.1}s]")
                });
            let outcome = self.send_message_with_source(
                context_id_str,
                &prompt_text,
                Some("android-audio"),
            );
            (block_id, Some(outcome))
        } else {
            (String::new(), None)
        };

        Ok(UploadedAudioClip {
            hash: expected_str,
            asset_block_id,
            duration_ms: info.duration_ms,
            bytes: info.byte_len,
            send_outcome,
        })
    }

    /// Explicitly upload a locally captured Standard MIDI File (`.mid`, `MThd`)
    /// into kernel CAS.
    ///
    /// When `trigger_turn` is `true` (**Send**), authors the `(Role::Asset,
    /// BlockKind::Text, ContentType::Media)` block in the target context and
    /// submits `summary_prompt` (optional caption + derived note/pedal summary)
    /// with `input_source = "android-midi"`.
    ///
    /// When `trigger_turn` is `false` (**Save**), stores the `.mid` durably in
    /// kernel CAS and local cache WITHOUT authoring any block into the target
    /// conversation context — guaranteeing a saved MIDI clip can never leak
    /// into later model hydration.
    pub fn upload_midi_clip(
        &self,
        context_id_str: &str,
        midi_bytes: &[u8],
        duration_ms: u64,
        summary_prompt: Option<&str>,
        trigger_turn: bool,
    ) -> Result<UploadedAudioClip, String> {
        if midi_bytes.len() < 14 || &midi_bytes[0..4] != b"MThd" {
            return Err("payload is not a valid Standard MIDI File (missing MThd header)".into());
        }
        if midi_bytes.len() > 1024 * 1024 {
            return Err(format!("MIDI clip too large ({} bytes)", midi_bytes.len()));
        }
        let context_id = parse_context_id(context_id_str)?;

        let contexts = self.rt.block_on(self.actor.list_contexts()).ok();
        if let Some(ref ctxs) = contexts
            && let Some((succ_id, succ_label)) = detect_rotation(ctxs, context_id)
        {
            let target = succ_label
                .or_else(|| succ_id.map(|id| id.short()))
                .unwrap_or_else(|| "successor".into());
            return Err(format!(
                "context rotated → {target}; switch to the live context before sending MIDI"
            ));
        }
        let cas_exec_context_id = contexts
            .as_ref()
            .and_then(|ctxs| ctxs.iter().find(|c| c.is_root_console && !c.archived))
            .map(|c| c.id)
            .unwrap_or(context_id);
        let principal_id = self
            .ensure_principal()
            .ok_or_else(|| "authenticated principal unknown".to_string())?;

        // 1. Stage bounded SMF bytes to `/tmp/kaijutsu-mobile-<uuid>.mid` over SFTP.
        let audio = self.audio.clone();
        let (staging_path, expected_hash) = self
            .rt
            .block_on(async move { audio.stage_bytes_to_tmp(midi_bytes, "mid").await })?;

        // 2. Ingest into kernel CAS, ALWAYS removing `/tmp` immediately afterwards.
        let cas_res = self.rt.block_on(self.actor.execute_kj(
            cas_exec_context_id,
            vec!["cas".into(), "put".into(), staging_path.clone()],
        ));
        let audio_cleanup = self.audio.clone();
        let cleanup_path = staging_path.clone();
        self.rt
            .block_on(async move { audio_cleanup.remove_tmp_file(&cleanup_path).await });

        let cas_out = cas_res.map_err(|e| format!("kj cas put transport failed: {e}"))?;
        if cas_out.exit_code != 0 {
            let msg = if !cas_out.stderr.trim().is_empty() {
                cas_out.stderr.trim().to_string()
            } else {
                cas_out.stdout.trim().to_string()
            };
            return Err(format!("kj cas put failed: {msg}"));
        }
        let server_hash_str = cas_out.stdout.trim().to_ascii_lowercase();
        let expected_str = expected_hash.to_string();
        if server_hash_str != expected_str {
            return Err(format!(
                "CAS hash mismatch after MIDI upload (expected {expected_str}, server returned {server_hash_str})"
            ));
        }

        // 3. Cache locally so transcript projection recognizes the hash cleanly.
        let _ = self.audio.cache_local_blob(midi_bytes, "audio/midi");

        // 4. Only author into the target conversation context and send the
        //    derived summary on explicit **Send** (`trigger_turn == true`).
        //    On **Save** (`trigger_turn == false`), keeping the SMF purely in
        //    kernel CAS ensures it never leaks into later model hydration.
        let (asset_block_id, send_outcome) = if trigger_turn {
            let mut req = kaijutsu_client::AuthorBlock::text(
                context_id,
                principal_id,
                Role::Asset,
                expected_str.clone(),
            );
            req.content_type = Some("audio/midi".to_string());
            let block_id = self
                .rt
                .block_on(self.actor.author_block(req))
                .map_err(|e| format!("authorBlock MIDI asset failed: {e}"))?
                .to_key();

            let prompt_text = summary_prompt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let secs = (duration_ms as f64) / 1000.0;
                    format!("[MIDI clip · {secs:.1}s]")
                });
            let outcome = self.send_message_with_source(
                context_id_str,
                &prompt_text,
                Some("android-midi"),
            );
            (block_id, Some(outcome))
        } else {
            (String::new(), None)
        };

        Ok(UploadedAudioClip {
            hash: expected_str,
            asset_block_id,
            duration_ms,
            bytes: midi_bytes.len(),
            send_outcome,
        })
    }

    /// Explicitly upload a locally picked (and downscaled) raster image into
    /// kernel CAS.
    ///
    /// When `trigger_turn` is `true` (**Send**), authors the `(Role::Asset,
    /// BlockKind::Text, ContentType::Media)` block in the target context and
    /// submits `caption` (or `"[Image attachment]"`) with
    /// `input_source = "android-image"`.
    ///
    /// When `trigger_turn` is `false` (**Save**), stores the image durably in
    /// kernel CAS and local cache WITHOUT authoring any block into the target
    /// conversation context — guaranteeing a saved image can never leak into
    /// later model hydration.
    pub fn upload_image_clip(
        &self,
        context_id_str: &str,
        image_bytes: &[u8],
        caption: Option<&str>,
        trigger_turn: bool,
    ) -> Result<UploadedImageClip, String> {
        let (mime, ext) = detect_image_format(image_bytes)?;
        let context_id = parse_context_id(context_id_str)?;

        let contexts = self.rt.block_on(self.actor.list_contexts()).ok();
        if let Some(ref ctxs) = contexts
            && let Some((succ_id, succ_label)) = detect_rotation(ctxs, context_id)
        {
            let target = succ_label
                .or_else(|| succ_id.map(|id| id.short()))
                .unwrap_or_else(|| "successor".into());
            return Err(format!(
                "context rotated → {target}; switch to the live context before sending image"
            ));
        }
        let cas_exec_context_id = contexts
            .as_ref()
            .and_then(|ctxs| ctxs.iter().find(|c| c.is_root_console && !c.archived))
            .map(|c| c.id)
            .unwrap_or(context_id);
        let principal_id = self
            .ensure_principal()
            .ok_or_else(|| "authenticated principal unknown".to_string())?;

        // 1. Stage bounded image bytes to `/tmp/kaijutsu-mobile-<uuid>.<ext>` over SFTP.
        let audio = self.audio.clone();
        let (staging_path, expected_hash) = self
            .rt
            .block_on(async move { audio.stage_bytes_to_tmp(image_bytes, ext).await })?;

        // 2. Ingest into kernel CAS, ALWAYS removing `/tmp` immediately afterwards.
        let cas_res = self.rt.block_on(self.actor.execute_kj(
            cas_exec_context_id,
            vec!["cas".into(), "put".into(), staging_path.clone()],
        ));
        let audio_cleanup = self.audio.clone();
        let cleanup_path = staging_path.clone();
        self.rt
            .block_on(async move { audio_cleanup.remove_tmp_file(&cleanup_path).await });

        let cas_out = cas_res.map_err(|e| format!("kj cas put transport failed: {e}"))?;
        if cas_out.exit_code != 0 {
            let msg = if !cas_out.stderr.trim().is_empty() {
                cas_out.stderr.trim().to_string()
            } else {
                cas_out.stdout.trim().to_string()
            };
            return Err(format!("kj cas put failed: {msg}"));
        }
        let server_hash_str = cas_out.stdout.trim().to_ascii_lowercase();
        let expected_str = expected_hash.to_string();
        if server_hash_str != expected_str {
            return Err(format!(
                "CAS hash mismatch after image upload (expected {expected_str}, server returned {server_hash_str})"
            ));
        }

        // 3. Populate local app-private CAS cache so the transcript renders immediately.
        let _ = self.audio.cache_local_blob(image_bytes, mime);

        // 4. Only author into the target context and trigger a turn on explicit Send.
        let (asset_block_id, send_outcome) = if trigger_turn {
            let mut req = kaijutsu_client::AuthorBlock::text(
                context_id,
                principal_id,
                Role::Asset,
                expected_str.clone(),
            );
            req.content_type = Some(mime.to_string());
            let block_id = self
                .rt
                .block_on(self.actor.author_block(req))
                .map_err(|e| format!("authorBlock image asset failed: {e}"))?
                .to_key();

            let prompt_text = caption
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| "[Image attachment]".to_string());
            let outcome = self.send_message_with_source(
                context_id_str,
                &prompt_text,
                Some("android-image"),
            );
            (block_id, Some(outcome))
        } else {
            (String::new(), None)
        };

        Ok(UploadedImageClip {
            hash: expected_str,
            asset_block_id,
            mime: mime.to_string(),
            bytes: image_bytes.len(),
            send_outcome,
        })
    }

    /// Resume a suspended actor (or cancel cooldown) when Android foregrounds.
    pub fn resume(&self) -> Result<(), String> {
        self.surface.set_suspended(false);
        self.rt
            .block_on(self.actor.resume())
            .map_err(|e| e.to_string())
    }

    /// Drop any live/wedged socket and redial immediately (network handoff).
    pub fn reconnect_now(&self) -> Result<(), String> {
        self.inner.lock().invalidate_transcript();
        self.surface.wake_reconnect();
        self.rt.block_on(self.actor.reconnect_now()).map_err(|e| e.to_string())
    }

    /// List all contexts projected for the Contexts tab and quick switcher.
    pub fn list_contexts(&self) -> Result<Vec<MobileContextSummary>, String> {
        let contexts = self
            .rt
            .block_on(self.actor.list_contexts())
            .map_err(|e| e.to_string())?;
        let open_ask_contexts: HashSet<ContextId> = self
            .actor
            .ledger()
            .borrow()
            .open
            .values()
            .filter_map(|a| a.context_id)
            .collect();
        Ok(project_contexts(&contexts, &open_ask_contexts))
    }

    /// Fetch and project a context's transcript. On the first call for a
    /// context (baseline), `fresh_public_replies` is always empty so history is
    /// never spoken aloud; subsequent refreshes emit only newly settled public
    /// assistant replies.
    pub fn refresh_transcript(
        &self,
        context_id_str: &str,
        reset_speech_baseline: bool,
    ) -> Result<MobileTranscriptSnapshot, String> {
        self.read_transcript(parse_context_id(context_id_str)?, TranscriptRead::Forced { reset_speech_baseline })?
            .ok_or_else(|| "forced refresh did not return a transcript".into())
    }

    /// Apply the active feed and preview open text. `None` means a live read
    /// confirmed the applied view is unchanged.
    pub fn poll_transcript(
        &self,
        context_id_str: &str,
        applied_token: Option<&str>,
    ) -> Result<Option<MobileTranscriptSnapshot>, String> {
        self.read_transcript(parse_context_id(context_id_str)?, TranscriptRead::Periodic { applied_token })
    }

    fn is_connected_at(&self, epoch: u64) -> bool {
        matches!(self.actor.current_status(), ConnectionStatus::Connected { .. })
            && self.actor.connection_epoch() == epoch
    }

    fn read_transcript(
        &self,
        context: ContextId,
        read: TranscriptRead<'_>,
    ) -> Result<Option<MobileTranscriptSnapshot>, String> {
        let _call = self.transcript_call.try_lock()
            .ok_or_else(|| "another transcript refresh is in flight".to_string())?;
        let epoch = self.actor.connection_epoch();
        let (generation, expected_revision, active, stamp) = {
            let mut inner = self.inner.lock();
            let active = inner.active_transcript.take().filter(|active| {
                active.context == context && active.epoch == epoch && self.is_connected_at(epoch)
            });
            (inner.transcript_generation, inner.transcript_revision(context), active, inner.transcript_stamp.take())
        };
        // Dropping a mirror closes its receiver. Avoid unsubscribe-by-ID: a
        // delayed teardown must not remove a replacement on the same context.
        if !self.is_connected_at(epoch) {
            return Err("not connected for transcript refresh".into());
        }
        let mut reset_speech_baseline = matches!(read, TranscriptRead::Forced { reset_speech_baseline: true });
        let (blocks, version, source) = match (active.map(|active| active.source), read) {
            (None, _) => {
                reset_speech_baseline = true;
                self.attach_transcript(context)?
            }
            (Some(TranscriptSource::Direct), _) => {
                let (blocks, version) = self.fetch_transcript_blocks(context)?;
                (blocks, version, Some(TranscriptSource::Direct))
            }
            (Some(TranscriptSource::Mirror(mut mirror)), TranscriptRead::Forced { .. }) => {
                let (blocks, version) = self.fetch_transcript_blocks(context)?;
                let source = if blocks.iter().any(held_drift_candidate) {
                    Some(TranscriptSource::Direct)
                } else if mirror.rebase(blocks.clone(), version).is_ok() {
                    Some(TranscriptSource::Mirror(mirror))
                } else {
                    // A rollback or broken receiver cannot rebase onto old
                    // queued events. The keyframe is still valid for this call.
                    None
                };
                (blocks, version, source)
            }
            (Some(TranscriptSource::Mirror(mut mirror)), TranscriptRead::Periodic { applied_token }) => {
                let result = self.rt.block_on(mirror.poll(&self.actor))?;
                if mirror.requires_authorized_snapshot() {
                    let (blocks, version) = self.fetch_transcript_blocks(context)?;
                    (blocks, version, Some(TranscriptSource::Direct))
                } else if result == MirrorPoll::Rehydrate {
                    drop(mirror);
                    reset_speech_baseline = true;
                    self.attach_transcript(context)?
                } else {
                    if result == MirrorPoll::Unchanged
                        && let Some(stamp) = stamp
                        && stamp.context == context && stamp.epoch == epoch
                        && applied_token == Some(stamp.token.as_str())
                        && !stamp.unknown_media.iter().any(|hash| self.audio.is_known_audio_hash(hash))
                    {
                        let mut inner = self.inner.lock();
                        self.check_transcript_read(&inner, context, generation, expected_revision, epoch)?;
                        inner.transcript_stamp = Some(stamp);
                        inner.active_transcript = Some(ActiveTranscript { context, epoch, source: TranscriptSource::Mirror(mirror) });
                        return Ok(None);
                    }
                    (mirror.blocks().to_vec(), mirror.version(), Some(TranscriptSource::Mirror(mirror)))
                }
            }
        };

        let mut inner = self.inner.lock();
        self.check_transcript_read(&inner, context, generation, expected_revision, epoch)?;
        let mirrored = matches!(&source, Some(TranscriptSource::Mirror(_)));
        let recovered = inner.commit_transcript(context, expected_revision, epoch, version, blocks)?;
        inner.active_transcript = source.map(|source| ActiveTranscript { context, epoch, source });
        let SessionInner { cached_transcripts, reply_trackers, projectors, transcript_stamp, .. } = &mut *inner;
        let blocks = &cached_transcripts[&context].blocks;
        let (reply_epoch, tracker) = reply_trackers.entry(context).or_default();
        let fresh_public_replies = if recovered || reset_speech_baseline || *reply_epoch != epoch || !tracker.is_hydrated() {
            tracker.seed_baseline(blocks);
            *reply_epoch = epoch;
            Vec::new()
        } else {
            tracker.drain_fresh_replies(blocks).into_iter()
                .map(|(block_id, text)| FreshReply { block_id, text })
                .collect()
        };

        let is_audio_hash = |hash: &str| self.audio.is_known_audio_hash(hash);
        // Capture unknown hashes before projection. If local CAS fills during
        // projection, checking them on the next poll is still safe.
        let unknown_media = if mirrored { unknown_media_hashes(blocks, is_audio_hash) } else { Vec::new() };
        let projected = projectors.entry(context).or_default()
            .project_with_audio_classifier(context, blocks, is_audio_hash);
        let refresh_token = mirrored.then(|| Uuid::now_v7().to_string());
        *transcript_stamp = refresh_token.as_ref().map(|token| TranscriptStamp {
            token: token.clone(), context, epoch, unknown_media,
        });

        Ok(Some(MobileTranscriptSnapshot {
            context_id: context.to_string(),
            blocks: projected,
            fresh_public_replies,
            refresh_token,
        }))
    }

    fn check_transcript_read(
        &self, inner: &SessionInner, context: ContextId, generation: u64,
        expected_revision: u64, epoch: u64,
    ) -> Result<(), String> {
        if generation != inner.transcript_generation || !self.is_connected_at(epoch) {
            return Err("connection changed during transcript refresh".into());
        }
        if inner.transcript_revision(context) != expected_revision {
            return Err("another transcript snapshot already arrived".into());
        }
        Ok(())
    }

    fn fetch_transcript_blocks(&self, context: ContextId) -> Result<(Vec<BlockSnapshot>, u64), String> {
        self.rt.block_on(self.actor.get_blocks_versioned(context, BlockQuery::All)).map_err(|e| e.to_string())
    }

    fn attach_transcript(&self, context: ContextId) -> Result<(Vec<BlockSnapshot>, u64, Option<TranscriptSource>), String> {
        let mirror = self.rt.block_on(TranscriptMirror::attach(&self.actor, context))?;
        let blocks = mirror.blocks().to_vec();
        let version = mirror.version();
        // Attach has just fetched an authorized keyframe, even when we must
        // avoid using this receiver for subsequent held-drift contents.
        let source = if mirror.requires_authorized_snapshot() { TranscriptSource::Direct } else { TranscriptSource::Mirror(mirror) };
        Ok((blocks, version, Some(source)))
    }

    /// Toggle local fold state on one block and return the re-projected transcript.
    pub fn toggle_block_fold(
        &self,
        context_id_str: &str,
        block_key: &str,
    ) -> Result<Vec<MobileBlock>, String> {
        let context_id = parse_context_id(context_id_str)?;
        let block_id = BlockId::from_key(block_key)
            .ok_or_else(|| format!("invalid block id: {block_key}"))?;
        let mut inner = self.inner.lock();
        let blocks = inner.cached_transcripts.get(&context_id)
            .filter(|cached| cached.epoch == self.actor.connection_epoch())
            .map(|cached| cached.blocks.clone())
            .ok_or_else(|| "transcript not loaded on the current connection".to_string())?;
        let projector = inner.projectors.entry(context_id).or_default();
        projector.toggle_fold(block_id, &blocks);
        Ok(projector.project_with_audio_classifier(context_id, &blocks, |h| {
            self.audio.is_known_audio_hash(h)
        }))
    }

    /// Explicitly submit a user message to `context_id` without touching the
    /// shared kernel compose draft (so an in-progress desktop draft is never
    /// clobbered). Checks rotation before sending and records a reconciliation
    /// handle if the transport fails mid-send.
    pub fn send_message(&self, context_id_str: &str, text: &str) -> SendOutcome {
        self.send_message_with_source(context_id_str, text, None)
    }

    /// Submit a user message with an optional `input_source` tag stored on the
    /// durable block record (e.g. `Some("android-speech")` for dictated input).
    pub fn send_message_with_source(
        &self,
        context_id_str: &str,
        text: &str,
        input_source: Option<&str>,
    ) -> SendOutcome {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return SendOutcome::Rejected {
                message: "message is empty".into(),
            };
        }
        let context_id = match parse_context_id(context_id_str) {
            Ok(id) => id,
            Err(message) => return SendOutcome::Rejected { message },
        };

        // Check destination liveness / rotation before sending.
        if let Ok(contexts) = self.rt.block_on(self.actor.list_contexts())
            && let Some((succ_id, succ_label)) = detect_rotation(&contexts, context_id)
        {
            return SendOutcome::DestinationRotated {
                old_context_id: context_id.to_string(),
                successor_id: succ_id.map(|id| id.to_string()),
                successor_label: succ_label,
            };
        }

        // Capture a fresh baseline right before sending so reconciliation does
        // not falsely match an earlier identical message (e.g. "ok").
        let my_principal = self.ensure_principal();
        let expected_revision = {
            let mut inner = self.inner.lock();
            inner.transcript_stamp = None;
            inner.transcript_revision(context_id)
        };
        let epoch = self.actor.connection_epoch();
        let (baseline_block_ids, baseline_known) = match self
            .rt
            .block_on(self.actor.get_blocks_versioned(context_id, BlockQuery::All))
        {
            Ok((bs, version)) => {
                let ids = bs.iter().map(|b| b.id).collect();
                let mut inner = self.inner.lock();
                if self.is_connected_at(epoch)
                    && inner.cached_transcripts.get(&context_id).is_none_or(|cached| {
                        cached.epoch != epoch || version >= cached.version
                    })
                {
                    // The IDs are still this send's baseline even when another
                    // read has already committed and owns the shared cache.
                    let _ = inner.commit_transcript(context_id, expected_revision, epoch, version, bs);
                }
                (ids, true)
            }
            Err(_) => {
                let inner = self.inner.lock();
                match inner.cached_transcripts.get(&context_id) {
                    Some(cached) => (cached.blocks.iter().map(|b| b.id).collect(), true),
                    None => (HashSet::new(), false),
                }
            }
        };

        let pending_id = Uuid::now_v7().to_string();
        self.inner.lock().pending.insert(
            pending_id.clone(),
            PendingSubmission {
                context_id,
                text: trimmed.to_string(),
                baseline_block_ids,
                baseline_known,
                author: my_principal,
            },
        );

        let source_opt = input_source
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match self
            .rt
            .block_on(self.actor.prompt_with_source(trimmed, context_id, source_opt))
        {
            Ok(block_id) => {
                self.inner.lock().pending.remove(&pending_id);
                SendOutcome::Sent { block_id }
            }
            Err(CallError::Refused(r)) => {
                self.inner.lock().pending.remove(&pending_id);
                SendOutcome::Rejected {
                    message: r.to_string(),
                }
            }
            Err(CallError::PermanentlyFailed(reason)) => {
                self.inner.lock().pending.remove(&pending_id);
                SendOutcome::Rejected { message: reason }
            }
            Err(CallError::NotReady(reason)) => {
                // Command was rejected locally before dispatch — never sent.
                self.inner.lock().pending.remove(&pending_id);
                SendOutcome::Rejected {
                    message: format!("not connected ({reason:?})"),
                }
            }
            Err(e) => SendOutcome::OutcomeUnknown {
                pending_id,
                reason: e.to_string(),
            },
        }
    }

    /// Reconcile an `OutcomeUnknown` submission against the kernel's durable
    /// block log by principal identity and message content before allowing a
    /// manual retry.
    pub fn reconcile_pending(&self, pending_id: &str) -> ReconcileOutcome {
        let Some(pending) = self.inner.lock().pending.get(pending_id).cloned() else {
            return ReconcileOutcome::StillOffline {
                reason: "pending submission state unavailable; refresh transcript before retrying"
                    .into(),
            };
        };

        let blocks = match self
            .rt
            .block_on(self.actor.get_all_blocks(pending.context_id))
        {
            Ok(b) => b,
            Err(e) => {
                return ReconcileOutcome::StillOffline {
                    reason: e.to_string(),
                };
            }
        };

        if let Some(matched) = find_reconciled_block(&blocks, &pending) {
            self.inner.lock().pending.remove(pending_id);
            return ReconcileOutcome::ConfirmedSent {
                block_id: matched.id.to_key(),
            };
        }

        if let Ok(contexts) = self.rt.block_on(self.actor.list_contexts())
            && let Some((succ_id, succ_label)) = detect_rotation(&contexts, pending.context_id)
        {
            self.inner.lock().pending.remove(pending_id);
            return ReconcileOutcome::DestinationRotated {
                old_context_id: pending.context_id.to_string(),
                successor_id: succ_id.map(|id| id.to_string()),
                successor_label: succ_label,
            };
        }

        self.inner.lock().pending.remove(pending_id);
        ReconcileOutcome::NotFound { can_retry: true }
    }

    /// Interrupt an active model turn (explicitly separate from stopping local
    /// TTS playback).
    pub fn interrupt_turn(&self, context_id_str: &str, immediate: bool) -> Result<bool, String> {
        let context_id = parse_context_id(context_id_str)?;
        self.rt
            .block_on(self.actor.interrupt_if_active(context_id, immediate))
            .map_err(|e| e.to_string())
    }

    /// List open asks from the live ledger watch, or full history via RPC.
    pub fn list_asks(&self, include_history: bool) -> Result<Vec<MobileAskRow>, String> {
        if !include_history && self.actor.ledger().borrow().open.is_empty() {
            return Ok(Vec::new());
        }
        let me = self.ensure_principal();
        let contexts = self
            .rt
            .block_on(self.actor.list_contexts())
            .unwrap_or_default();
        let labels: HashMap<ContextId, String> = contexts
            .into_iter()
            .map(|c| {
                let label = if c.label.is_empty() {
                    c.id.short()
                } else {
                    c.label
                };
                (c.id, label)
            })
            .collect();

        let summaries = if include_history {
            let listing = self
                .rt
                .block_on(self.actor.list_asks(AskFilter::default()))
                .map_err(|e| e.to_string())?;
            listing.asks
        } else {
            self.actor
                .ledger()
                .borrow()
                .open
                .values()
                .cloned()
                .collect()
        };

        let mut rows: Vec<MobileAskRow> = summaries
            .iter()
            .map(|s| project_ask_summary(s, me, &labels))
            .collect();
        rows.sort_by(|a, b| {
            b.is_open
                .cmp(&a.is_open)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
        });
        Ok(rows)
    }

    /// Fetch full detail for one ask.
    pub fn get_ask_detail(&self, request_id: &str) -> Result<Option<MobileAskDetail>, String> {
        let me = self.ensure_principal();
        let detail = self
            .rt
            .block_on(self.actor.get_ask(request_id.to_string()))
            .map_err(|e| e.to_string())?;
        let Some(detail) = detail else {
            return Ok(None);
        };
        let contexts = self
            .rt
            .block_on(self.actor.list_contexts())
            .unwrap_or_default();
        let labels: HashMap<ContextId, String> = contexts
            .into_iter()
            .map(|c| (c.id, if c.label.is_empty() { c.id.short() } else { c.label }))
            .collect();
        Ok(Some(project_ask_detail(&detail, me, &labels)))
    }

    /// Decide an ask from the authenticated in-app Ledger UI.
    ///
    /// When denying with an explicit `reason`, invokes `kj ledger deny --reason`
    /// on the root/current context if needed; otherwise calls the typed
    /// `decide_ask` RPC directly.
    pub fn decide_ask(
        &self,
        request_id: &str,
        action: MobileAskAction,
        reason: Option<String>,
    ) -> Result<(), String> {
        if action == MobileAskAction::Deny
            && let Some(reason_text) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            let contexts = self
                .rt
                .block_on(self.actor.list_contexts())
                .map_err(|e| e.to_string())?;
            let root = contexts
                .iter()
                .find(|c| c.is_root_console)
                .or_else(|| contexts.first())
                .ok_or_else(|| "no context available to run kj ledger deny".to_string())?;
            let res = self
                .rt
                .block_on(self.actor.execute_kj(
                    root.id,
                    vec![
                        "ledger".into(),
                        "deny".into(),
                        request_id.to_string(),
                        "--reason".into(),
                        reason_text.to_string(),
                    ],
                ))
                .map_err(|e| e.to_string())?;
            return if res.exit_code == 0 {
                Ok(())
            } else {
                Err(if res.stderr.trim().is_empty() {
                    res.stdout
                } else {
                    res.stderr
                })
            };
        }

        let (verdict, remember) = match action {
            MobileAskAction::AllowOnce => (AskVerdict::Allow, None),
            MobileAskAction::AllowAlways => (
                AskVerdict::Allow,
                Some(Remember {
                    scope: RememberScope::Always,
                    family: false,
                }),
            ),
            MobileAskAction::AllowForCharacter => (
                AskVerdict::Allow,
                Some(Remember {
                    scope: RememberScope::Character,
                    family: false,
                }),
            ),
            MobileAskAction::AllowForCharacterFamily => (
                AskVerdict::Allow,
                Some(Remember {
                    scope: RememberScope::Character,
                    family: true,
                }),
            ),
            MobileAskAction::Deny => (AskVerdict::Deny, None),
        };
        let answer = self
            .rt
            .block_on(
                self.actor
                    .decide_ask(request_id.to_string(), verdict, remember),
            )
            .map_err(|e| e.to_string())?;
        match answer {
            Ok(_) => Ok(()),
            Err(failure) => Err(failure.message),
        }
    }

    /// Escalate (or take over, when `take_over == true`) a pending ask.
    pub fn escalate_ask(&self, request_id: &str, take_over: bool) -> Result<(), String> {
        let to = if take_over {
            Some(
                self.ensure_principal()
                    .ok_or_else(|| "authenticated principal unknown".to_string())?,
            )
        } else {
            None
        };
        let answer = self
            .rt
            .block_on(self.actor.escalate_ask(request_id.to_string(), to))
            .map_err(|e| e.to_string())?;
        match answer {
            Ok(_) => Ok(()),
            Err(failure) => Err(failure.message),
        }
    }

    /// Execute a Quick `kj` command (e.g. `["system", "status"]`).
    pub fn execute_kj(
        &self,
        context_id_str: &str,
        argv: Vec<String>,
    ) -> Result<MobileKjResult, String> {
        let context_id = parse_context_id(context_id_str)?;
        let res = self
            .rt
            .block_on(self.actor.execute_kj(context_id, argv))
            .map_err(|e| e.to_string())?;
        let message = if !res.stdout.trim().is_empty() {
            res.stdout
        } else {
            res.stderr
        };
        Ok(MobileKjResult {
            ok: res.exit_code == 0,
            message,
        })
    }

    fn ensure_principal(&self) -> Option<PrincipalId> {
        if let Some((id, _)) = self.inner.lock().me {
            return Some(id);
        }
        if let Ok(identity) = self.rt.block_on(self.actor.whoami()) {
            self.inner.lock().me = Some((identity.principal_id, identity.display_name));
            return Some(identity.principal_id);
        }
        None
    }
}

fn held_drift_candidate(block: &BlockSnapshot) -> bool {
    block.kind == BlockKind::Drift && (block.is_held_drift() || block.excluded)
}

fn unknown_media_hashes(blocks: &[BlockSnapshot], is_audio_hash: impl Fn(&str) -> bool) -> Vec<String> {
    blocks.iter().filter(|block| {
        block.status != Status::Draft && !block.excluded && block.content_type == ContentType::Media
    }).filter_map(|block| {
        let hash = block.content.trim();
        (kaijutsu_cas::ContentHash::from_str_checked(hash).is_ok() && !is_audio_hash(hash))
            .then(|| hash.to_string())
    }).collect()
}

fn parse_context_id(s: &str) -> Result<ContextId, String> {
    ContextId::parse(s).map_err(|e| format!("invalid context id '{s}': {e}"))
}

/// Find whether `target` has been archived (for instance via `kj context rotate`)
/// and locate a live successor sharing its performer or label so the UI can ask
/// the person to confirm before retrying.
fn detect_rotation(
    contexts: &[kaijutsu_client::ContextInfo],
    target: ContextId,
) -> Option<(Option<ContextId>, Option<String>)> {
    let old = contexts.iter().find(|c| c.id == target)?;
    if !old.archived {
        return None;
    }
    let successor = contexts
        .iter()
        .filter(|c| !c.archived && c.id != target)
        .find(|c| {
            (!old.label.is_empty() && c.label == old.label)
                || (old.performer.is_some() && c.performer == old.performer)
        });
    Some((
        successor.map(|c| c.id),
        successor.map(|c| {
            if c.label.is_empty() {
                c.id.short()
            } else {
                c.label.clone()
            }
        }),
    ))
}

/// Match an unacknowledged submission against new blocks added after the
/// baseline snapshot, comparing author identity and trimmed text. Fails closed
/// if the baseline or authenticated principal was not known at send time.
fn find_reconciled_block<'a>(
    blocks: &'a [BlockSnapshot],
    pending: &PendingSubmission,
) -> Option<&'a BlockSnapshot> {
    if !pending.baseline_known {
        return None;
    }
    let expected_author = pending.author?;
    blocks.iter().rev().find(|b| {
        !pending.baseline_block_ids.contains(&b.id)
            && b.role == Role::User
            && b.kind == BlockKind::Text
            && b.content.trim() == pending.text
            && b.id.principal_id == expected_author
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_transcript_cannot_replace_an_accepted_snapshot_or_recovery() {
        let context = ContextId::new();
        let id = BlockId::new(context, PrincipalId::new(), 1);
        let blocks = |text| vec![BlockSnapshot::text(id, None, Role::User, text)];
        for (accepted, delayed) in [(11, 9), (3, 12)] {
            let mut inner = SessionInner::default();
            inner.commit_transcript(context, 0, 1, 10, blocks("Initial.")).unwrap();
            let observed = inner.transcript_revision(context);

            // Both reads started from revision 1. This also exercises the
            // commit guard used by pre-send reads of the shared cache.
            let recovered = inner.commit_transcript(context, observed, 1, accepted, blocks("Accepted.")).unwrap();
            assert_eq!(recovered, accepted < 10);
            let stamp = TranscriptStamp { token: "accepted".into(), context, epoch: 1, unknown_media: Vec::new() };
            inner.transcript_stamp = Some(stamp.clone());
            assert!(inner.commit_transcript(context, observed, 1, delayed, blocks("Delayed.")).is_err());
            let cached = &inner.cached_transcripts[&context];
            assert_eq!(cached.version, accepted);
            assert_eq!(cached.blocks[0].content, "Accepted.");
            assert!(inner.transcript_stamp.as_ref() == Some(&stamp));
        }
    }

    #[test]
    fn only_held_or_excluded_drifts_need_direct_authorized_reads() {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        let drift = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Drift)
            .status(Status::Done).build();
        let draft = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .status(Status::Draft).build();
        let chart = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .content_type(ContentType::Abc).build();
        assert!(![drift.clone(), draft, chart].iter().any(held_drift_candidate));

        let mut held = drift.clone();
        held.status = Status::Pending;
        assert!(held_drift_candidate(&held));
        let mut excluded = drift;
        excluded.excluded = true;
        assert!(held_drift_candidate(&excluded));
    }

    #[test]
    fn unknown_media_is_tracked_until_local_audio_classification_is_known() {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        let media = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .content_type(ContentType::Media)
            .content(kaijutsu_cas::ContentHash::from_data(b"fixture").to_string())
            .build();
        assert_eq!(unknown_media_hashes(std::slice::from_ref(&media), |_| false), vec![media.content.clone()]);
        assert!(unknown_media_hashes(&[media], |_| true).is_empty());
    }

    #[test]
    fn reconcile_matches_new_user_block_by_author_and_text_ignoring_baseline() {
        let ctx = ContextId::new();
        let me = PrincipalId::new();
        let other = PrincipalId::new();

        let old_same_text = BlockSnapshot::text(BlockId::new(ctx, me, 1), None, Role::User, "hi");
        let other_author = BlockSnapshot::text(BlockId::new(ctx, other, 2), None, Role::User, "hi");
        let mine_new = BlockSnapshot::text(BlockId::new(ctx, me, 3), None, Role::User, "hi");

        let pending = PendingSubmission {
            context_id: ctx,
            text: "hi".into(),
            baseline_block_ids: HashSet::from([old_same_text.id]),
            baseline_known: true,
            author: Some(me),
        };

        // Baseline block + different author must NOT falsely confirm send.
        assert!(find_reconciled_block(&[old_same_text.clone(), other_author.clone()], &pending).is_none());

        // New block by our principal with matching text confirms send!
        let blocks = [old_same_text, other_author, mine_new.clone()];
        let found = find_reconciled_block(&blocks, &pending).expect("must match our new block");
        assert_eq!(found.id, mine_new.id);
    }
}
