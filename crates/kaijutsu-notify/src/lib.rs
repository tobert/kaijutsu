//! Standalone Kaijutsu notification bridge (`kaijutsu-server` → `ntfy` / UnifiedPush).

pub mod ntfy;
pub mod policy;

pub use ntfy::NtfyPublisher;
pub use policy::{
    AskAlertCandidate, AskAlertStage, FilterDecision, NotifyPolicy, PAYLOAD_VERSION,
    ParsedNotifyBlock, PolicyGate, Priority, QuietHours, UnifiedPushPayload, parse_notify_content,
};
