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

pub mod draft;
pub mod identity;
#[cfg(feature = "jni")]
pub mod jni_bridge;
pub mod notify;
pub mod projection;
pub mod session;

pub use draft::{DraftPhase, LocalDraft};
pub use identity::{KeypairMaterial, fingerprint_from_openssh_private, generate_ed25519_keypair};
pub use notify::{NOTIFY_PAYLOAD_VERSION, NotifyPayload, NotifyPriority, parse_notify_payload};
pub use projection::{
    FreshReplyTracker, MobileAskDetail, MobileAskOffer, MobileAskRow, MobileBlock,
    MobileBlockTone, MobileContextSummary, MobileTranscriptProjector, is_public_assistant_block,
};
pub use session::{
    FreshReply, MobileAskAction, MobileConnectConfig, MobileConnectionState, MobileKjResult,
    MobileSession, MobileTranscriptSnapshot, ReconcileOutcome, SendOutcome,
};
