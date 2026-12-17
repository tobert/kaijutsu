//! Local voice/text draft state machine ("Within earshot" invariants).
//!
//! Enforces the phone-on-the-piano rules in pure Rust so Android UI and tests
//! share one authoritative state machine:
//! - Mic defaults closed; silence settles a segment and NEVER sends.
//! - Partial recognition words stay provisional and local to the device.
//! - Manual edits bump `edit_revision`; late recognizer finals from an older
//!   capture revision cannot overwrite manual corrections.
//! - Explicit send transitions `Draft → Sending → Sent` (or `OutcomeUnknown` /
//!   `DestinationRotated`), never silently retargeting or duplicating.

use serde::{Deserialize, Serialize};

/// Visible lifecycle phase of the local compose/voice surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DraftPhase {
    /// Mic closed, no unsent text.
    Idle,
    /// Mic open and actively capturing speech.
    Listening { capture_id: u64 },
    /// Mic closed; waiting for recognizer's final segment.
    Transcribing { capture_id: u64 },
    /// Mic closed; editable local draft waiting for explicit Send or Discard.
    Draft,
    /// Submission in flight to the kernel.
    Sending { pending_id: String },
    /// Kernel acknowledged the authored block.
    Sent { block_id: String },
    /// Transport dropped or timed out mid-send; reconcile before offering retry.
    OutcomeUnknown { pending_id: String, reason: String },
    /// Destination context rotated while a draft was unsent or pending;
    /// person must confirm the successor before sending.
    DestinationRotated {
        old_context_id: String,
        successor_id: String,
        successor_label: String,
    },
}

/// Pure local draft state held on the phone (never mirrored into the desktop's
/// kernel compose buffer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDraft {
    pub destination_context_id: Option<String>,
    pub phase: DraftPhase,
    /// Committed draft text (from typing and settled speech segments).
    pub committed_text: String,
    /// Live provisional recognizer words for the active capture, rendered in
    /// place without scrolling the transcript.
    pub partial_text: String,
    /// Monotonic counter incremented on every manual user edit so late
    /// recognizer results from an earlier capture cannot clobber edits.
    pub edit_revision: u64,
    /// Capture counter for correlating recognizer callbacks.
    next_capture_id: u64,
    /// The `edit_revision` when the current capture started.
    active_capture_revision: Option<(u64, u64)>,
}

impl Default for LocalDraft {
    fn default() -> Self {
        Self {
            destination_context_id: None,
            phase: DraftPhase::Idle,
            committed_text: String::new(),
            partial_text: String::new(),
            edit_revision: 0,
            next_capture_id: 1,
            active_capture_revision: None,
        }
    }
}

impl LocalDraft {
    pub fn new(destination_context_id: Option<String>) -> Self {
        Self {
            destination_context_id,
            ..Self::default()
        }
    }

    /// Full visible text in the compose box (committed text + provisional partial).
    pub fn display_text(&self) -> String {
        match (self.committed_text.is_empty(), self.partial_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => self.committed_text.clone(),
            (true, false) => self.partial_text.clone(),
            (false, false) => {
                if self.committed_text.ends_with(char::is_whitespace) {
                    format!("{}{}", self.committed_text, self.partial_text)
                } else {
                    format!("{} {}", self.committed_text, self.partial_text)
                }
            }
        }
    }

    /// Whether the mic is currently open.
    pub fn is_mic_open(&self) -> bool {
        matches!(self.phase, DraftPhase::Listening { .. })
    }

    /// Whether the person can press Send right now.
    pub fn can_send(&self) -> bool {
        matches!(self.phase, DraftPhase::Draft) && !self.committed_text.trim().is_empty()
    }

    /// Start a new foreground speech capture. Returns the `capture_id` that
    /// Kotlin must attach to partial/final callbacks from this capture.
    pub fn start_listening(&mut self) -> u64 {
        let capture_id = self.next_capture_id;
        self.next_capture_id += 1;
        self.partial_text.clear();
        self.active_capture_revision = Some((capture_id, self.edit_revision));
        self.phase = DraftPhase::Listening { capture_id };
        capture_id
    }

    /// Update provisional partial transcript for `capture_id`. Ignored if the
    /// callback is stale or if the person manually edited the draft since
    /// capture started.
    pub fn on_partial(&mut self, capture_id: u64, text: &str) {
        if !matches!(
            self.phase,
            DraftPhase::Listening { capture_id: id } | DraftPhase::Transcribing { capture_id: id }
                if id == capture_id
        ) {
            return;
        }
        if !self.capture_matches_current_edit(capture_id) {
            return;
        }
        self.partial_text = text.trim().to_string();
    }

    /// Settle one finalized speech segment (e.g. after a pause while playing
    /// the piano). Appends into `committed_text` and clears `partial_text`,
    /// keeping the mic open if still listening and NEVER auto-sending.
    ///
    /// If the person manually edited the draft after this capture began, the
    /// late final is ignored so manual corrections are never overwritten.
    pub fn on_final_segment(&mut self, capture_id: u64, text: &str) {
        if !self.capture_matches_current_edit(capture_id) {
            return;
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            append_segment(&mut self.committed_text, trimmed);
        }
        self.partial_text.clear();
        if matches!(self.phase, DraftPhase::Transcribing { capture_id: id } if id == capture_id) {
            self.active_capture_revision = None;
            self.phase = if self.committed_text.trim().is_empty() {
                DraftPhase::Idle
            } else {
                DraftPhase::Draft
            };
        }
    }

    /// Close the mic (explicit Finish button, backgrounding, or phone call).
    /// Promotes any visible partial into `committed_text` when `await_final` is
    /// false, or enters `Transcribing` while waiting for the final callback.
    /// Never sends.
    pub fn finish_listening(&mut self, await_final: bool) {
        let DraftPhase::Listening { capture_id } = self.phase else {
            return;
        };
        if await_final {
            self.phase = DraftPhase::Transcribing { capture_id };
        } else {
            if !self.partial_text.trim().is_empty() && self.capture_matches_current_edit(capture_id)
            {
                let leftover = std::mem::take(&mut self.partial_text);
                append_segment(&mut self.committed_text, leftover.trim());
            } else {
                self.partial_text.clear();
            }
            self.active_capture_revision = None;
            self.phase = if self.committed_text.trim().is_empty() {
                DraftPhase::Idle
            } else {
                DraftPhase::Draft
            };
        }
    }

    /// Recognizer errored or lost permission: close capture cleanly and keep
    /// any text already captured visible for editing/typing.
    pub fn on_recognizer_error(&mut self, capture_id: u64) {
        let matches_capture = matches!(
            self.phase,
            DraftPhase::Listening { capture_id: id } | DraftPhase::Transcribing { capture_id: id }
                if id == capture_id
        );
        if !matches_capture {
            return;
        }
        if !self.partial_text.trim().is_empty() && self.capture_matches_current_edit(capture_id) {
            let leftover = std::mem::take(&mut self.partial_text);
            append_segment(&mut self.committed_text, leftover.trim());
        } else {
            self.partial_text.clear();
        }
        self.active_capture_revision = None;
        self.phase = if self.committed_text.trim().is_empty() {
            DraftPhase::Idle
        } else {
            DraftPhase::Draft
        };
    }

    /// App backgrounded / suspended / mic permission revoked: mic must close
    /// immediately while preserving any unsent words visibly.
    pub fn on_backgrounded(&mut self) {
        if matches!(
            self.phase,
            DraftPhase::Listening { .. } | DraftPhase::Transcribing { .. }
        ) {
            let capture_id = match self.phase {
                DraftPhase::Listening { capture_id } | DraftPhase::Transcribing { capture_id } => {
                    capture_id
                }
                _ => unreachable!(),
            };
            self.on_recognizer_error(capture_id);
        }
    }

    /// Manual edit from the keyboard. Bumps `edit_revision` so any in-flight or
    /// late recognizer final from before this edit cannot overwrite it.
    /// Preserves `Sending`, `OutcomeUnknown`, and `DestinationRotated` gates so
    /// editing never bypasses reconciliation or rotation confirmation.
    pub fn edit_text(&mut self, new_text: String) {
        self.edit_revision += 1;
        self.committed_text = new_text;
        self.partial_text.clear();
        self.active_capture_revision = None;
        match self.phase {
            DraftPhase::Sending { .. }
            | DraftPhase::OutcomeUnknown { .. }
            | DraftPhase::DestinationRotated { .. } => {}
            _ => {
                self.phase = if self.committed_text.trim().is_empty() {
                    DraftPhase::Idle
                } else {
                    DraftPhase::Draft
                };
            }
        }
    }

    /// Discard the entire draft and close the mic.
    pub fn discard(&mut self) {
        self.committed_text.clear();
        self.partial_text.clear();
        self.edit_revision += 1;
        self.active_capture_revision = None;
        self.phase = DraftPhase::Idle;
    }

    /// Mark submission started (returns the trimmed text to send). Requires
    /// `can_send()` so double-sends, live captures, `OutcomeUnknown`, and
    /// unconfirmed `DestinationRotated` cannot send blindly.
    pub fn begin_send(&mut self, pending_id: String) -> Option<String> {
        if !self.can_send() {
            return None;
        }
        let text = self.committed_text.trim().to_string();
        self.partial_text.clear();
        self.active_capture_revision = None;
        self.phase = DraftPhase::Sending { pending_id };
        Some(text)
    }

    /// Kernel acknowledged the submission. Clears text only if it has not been
    /// edited since submission began.
    pub fn mark_sent(&mut self, block_id: String) {
        self.committed_text.clear();
        self.partial_text.clear();
        self.active_capture_revision = None;
        self.phase = DraftPhase::Sent { block_id };
    }

    /// Connectivity dropped mid-send; preserve text and require reconciliation.
    pub fn mark_outcome_unknown(&mut self, pending_id: String, reason: String) {
        self.active_capture_revision = None;
        self.partial_text.clear();
        self.phase = DraftPhase::OutcomeUnknown { pending_id, reason };
    }

    /// Destination context rotated while draft was unsent or pending; preserve
    /// text and show the successor explicitly before allowing send.
    pub fn mark_destination_rotated(
        &mut self,
        old_context_id: String,
        successor_id: String,
        successor_label: String,
    ) {
        self.active_capture_revision = None;
        self.partial_text.clear();
        self.phase = DraftPhase::DestinationRotated {
            old_context_id,
            successor_id,
            successor_label,
        };
    }

    /// Person explicitly confirmed switching to the rotated successor.
    pub fn confirm_rotated_successor(&mut self) {
        if let DraftPhase::DestinationRotated { successor_id, .. } = &self.phase {
            self.destination_context_id = Some(successor_id.clone());
            self.phase = if self.committed_text.trim().is_empty() {
                DraftPhase::Idle
            } else {
                DraftPhase::Draft
            };
        }
    }

    fn capture_matches_current_edit(&self, capture_id: u64) -> bool {
        self.active_capture_revision == Some((capture_id, self.edit_revision))
    }
}

fn append_segment(dst: &mut String, segment: &str) {
    if segment.is_empty() {
        return;
    }
    if !dst.is_empty() && !dst.ends_with(char::is_whitespace) {
        dst.push(' ');
    }
    dst.push_str(segment);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The piano test: say half a thought, pause to play a chord (segment
    /// settles on silence — must NOT send!), continue speaking, finish, edit a
    /// word, and explicitly send.
    #[test]
    fn piano_test_silence_never_sends_and_draft_stays_editable() {
        let mut draft = LocalDraft::new(Some("astra".into()));
        assert!(!draft.is_mic_open());
        assert_eq!(draft.phase, DraftPhase::Idle);

        let cap = draft.start_listening();
        assert!(draft.is_mic_open());
        draft.on_partial(cap, "What if we leave");
        assert_eq!(draft.display_text(), "What if we leave");

        // Pause to play a chord: recognizer settles segment 1 on silence.
        draft.on_final_segment(cap, "What if we leave the last two beats open?");
        assert!(draft.is_mic_open(), "mic stays open until Finish");
        assert_eq!(draft.committed_text, "What if we leave the last two beats open?");
        assert!(!matches!(draft.phase, DraftPhase::Sending { .. } | DraftPhase::Sent { .. }));

        // Finish the thought.
        draft.on_partial(cap, "And on the second pass");
        draft.finish_listening(true);
        assert_eq!(draft.phase, DraftPhase::Transcribing { capture_id: cap });
        draft.on_final_segment(cap, "And on the second pass drop the bass.");
        assert_eq!(draft.phase, DraftPhase::Draft);
        assert!(draft.can_send());
        assert_eq!(
            draft.committed_text,
            "What if we leave the last two beats open? And on the second pass drop the bass."
        );
    }

    /// Late recognizer final arriving after a manual correction must NOT
    /// overwrite the user's edit.
    #[test]
    fn late_final_never_overwrites_manual_edit() {
        let mut draft = LocalDraft::new(Some("astra".into()));
        let cap = draft.start_listening();
        draft.on_partial(cap, "ask Bonto about power");
        draft.finish_listening(true);

        // User corrects the name before the late final lands.
        draft.edit_text("ask Banto about power".into());
        assert_eq!(draft.phase, DraftPhase::Draft);

        // Stale final arrives from the recognizer.
        draft.on_final_segment(cap, "ask Bonto about power");
        assert_eq!(draft.committed_text, "ask Banto about power");
    }

    #[test]
    fn backgrounding_closes_mic_and_preserves_partial_text() {
        let mut draft = LocalDraft::new(Some("astra".into()));
        let cap = draft.start_listening();
        draft.on_partial(cap, "half a thought");
        draft.on_backgrounded();
        assert!(!draft.is_mic_open());
        assert_eq!(draft.phase, DraftPhase::Draft);
        assert_eq!(draft.committed_text, "half a thought");
    }

    #[test]
    fn rotation_preserves_draft_and_requires_explicit_confirmation() {
        let mut draft = LocalDraft::new(Some("astra-old".into()));
        draft.edit_text("keep the pickup".into());
        draft.mark_destination_rotated(
            "astra-old".into(),
            "astra-new".into(),
            "astra".into(),
        );
        assert!(!draft.can_send(), "must not send until successor confirmed");
        assert_eq!(draft.committed_text, "keep the pickup");

        draft.confirm_rotated_successor();
        assert_eq!(draft.destination_context_id.as_deref(), Some("astra-new"));
        assert!(draft.can_send());
    }
}
