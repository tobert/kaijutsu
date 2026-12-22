//! Voice draft state for `kaijutsu-xr`, reusing `kaijutsu_client::local_draft`.
//!
//! Targets nagaya `lfm3-omni` first, with interchangeable Gemini/OpenAI slots.
//! Enforces the same safe invariants as Android: mic defaults closed, silence
//! never sends, `calm` closes the mic while keeping partial words, and the
//! headset view renders an unmistakable mic-open halo whenever `is_mic_open()`.

use kaijutsu_client::local_draft::{DraftPhase, LocalDraft};
use serde::{Deserialize, Serialize};

/// Planned voice/omni model backend slot for headset dictation and turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceBackend {
    /// Local nagaya omni model (default first target).
    Lfm3Omni,
    /// Hosted Gemini audio/omni route when configured.
    Gemini,
    /// Hosted OpenAI route when configured.
    OpenAi,
}

impl Default for VoiceBackend {
    fn default() -> Self {
        Self::Lfm3Omni
    }
}

/// Headset voice state backed by the shared [`LocalDraft`] state machine.
#[derive(Debug, Clone)]
pub struct XrVoice {
    pub backend: VoiceBackend,
    pub draft: LocalDraft,
}

impl Default for XrVoice {
    fn default() -> Self {
        Self::new(VoiceBackend::Lfm3Omni, None)
    }
}

impl XrVoice {
    pub fn new(backend: VoiceBackend, destination_context_id: Option<String>) -> Self {
        Self {
            backend,
            draft: LocalDraft::new(destination_context_id),
        }
    }

    pub fn is_mic_open(&self) -> bool {
        self.draft.is_mic_open()
    }

    /// Toggle voice capture: opening allocates a new capture id; closing waits
    /// for no network call and leaves any words in an editable local draft.
    pub fn toggle_mic(&mut self) -> bool {
        if self.draft.is_mic_open() {
            self.draft.finish_listening(false);
            false
        } else {
            self.draft.start_listening();
            true
        }
    }

    /// Entering `calm` closes the mic cleanly while preserving partial words.
    pub fn on_calm(&mut self) {
        self.draft.on_backgrounded();
    }

    pub fn phase(&self) -> &DraftPhase {
        &self.draft.phase
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_starts_closed_and_calm_closes_it_safely() {
        let mut voice = XrVoice::default();
        assert!(!voice.is_mic_open());
        assert_eq!(voice.backend, VoiceBackend::Lfm3Omni);
        assert!(voice.toggle_mic());
        assert!(voice.is_mic_open());

        let cap = match voice.phase() {
            DraftPhase::Listening { capture_id } => *capture_id,
            other => panic!("expected Listening, got {other:?}"),
        };
        voice.draft.on_partial(cap, "take it from bar five");
        voice.on_calm();
        assert!(!voice.is_mic_open());
        assert_eq!(voice.draft.committed_text, "take it from bar five");
        assert!(voice.draft.can_send());
    }
}
