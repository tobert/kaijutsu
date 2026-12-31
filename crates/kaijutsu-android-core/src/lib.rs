//! Mobile Rust core for Kaijutsu Android.
//!
//! Wraps `kaijutsu-client` and `kaijutsu-present` behind a small, mobile-focused
//! API enforcing the *Within earshot* invariants (`docs/android.md`):
//! - On-device Ed25519 key generation and private TOFU/pinned SSH host-key verification
//! - Explicit `suspend` / `resume` / `reconnect_now` mobile lifecycle
//! - Local-only voice/typed draft state machine (silence never sends; late finals
//!   never overwrite manual edits)
//! - Direct typed prompt submission without clobbering desktop drafts, plus
//!   mid-send reconciliation-by-identity and rotation detection
//! - Fresh-only public assistant reply tracking for opt-in TTS
//! - Content-free UnifiedPush (`ntfy`) payload parsing

pub mod audio;
pub mod draft;
pub mod identity;
#[cfg(feature = "jni")]
pub mod jni_bridge;
pub mod media;
pub mod notify;
pub mod projection;
pub mod session;
pub mod surface;
mod transcript_mirror;

pub use audio::{
    AudioOutputEvent, DecodedAudio, FRAME_ERROR, FRAME_FLUSH, FRAME_PLAY_PCM,
    MAX_CLIP_UPLOAD_BYTES, MobileAudioStatus, MobileBeatSnapshot, MobileStandTelemetry,
    OUTPUT_CHANNELS, OUTPUT_SAMPLE_RATE, WavClipInfo, compute_compensated_delay_ms,
    decode_audio_frame, decode_audio_to_pcm16, encode_audio_frame, encode_error_frame,
    is_audio_magic, validate_wav_clip,
};
pub use draft::{DraftPhase, LocalDraft};
pub use identity::{KeypairMaterial, fingerprint_from_openssh_private, generate_ed25519_keypair};
pub use media::{
    AbcLayoutManifest, AbcSystemMeta, AbcVoiceMeta, MAX_IMAGE_UPLOAD_BYTES, MEDIA_FRAME_AUDIO,
    MEDIA_FRAME_BYTES, MEDIA_FRAME_ERROR, detect_image_format, encode_media_audio_frame,
    encode_media_bytes_frame, encode_media_error_frame, engrave_abc_to_svg, last_abc_engrave_ms,
    measure_abc_systems, measure_abc_systems_for_voice, render_abc_system_png,
    render_abc_system_png_for_voice, render_abc_to_png, render_svg_to_png,
};
pub use notify::{NOTIFY_PAYLOAD_VERSION, NotifyPayload, NotifyPriority, parse_notify_payload};
pub use projection::{
    FreshReplyTracker, MobileAskDetail, MobileAskOffer, MobileAskRow, MobileAudioRef, MobileBlock,
    MobileBlockTone, MobileContextSummary, MobileTranscriptProjector, MobileVisual,
    extract_audio_refs, extract_visuals, is_public_assistant_block,
};
pub use session::{
    FreshReply, MobileAskAction, MobileConnectConfig, MobileConnectionState, MobileKjResult,
    MobileSession, MobileTranscriptSnapshot, ReconcileOutcome, SendOutcome, UploadedAudioClip,
    UploadedImageClip,
};
pub use surface::{IncomingSurfaceCommand, MobileSurfaceController};
