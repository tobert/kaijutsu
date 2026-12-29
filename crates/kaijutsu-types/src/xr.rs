//! Typed XR headset command and scene-state domain types (Protocol v2).
//!
//! Shared between `kaijutsu-kernel` (dispatching `kj xr` over `XrRegistry`),
//! `kaijutsu-wire` (marshalling `xr.capnp`), `kaijutsu-server` (bridging
//! `kaijutsu-xr`), and `kaijutsu-xr` (enforcing local headset safety).
//!
//! Deliberately excludes any remote microphone-open command; only local
//! headset controls toggle the microphone.

use serde::{Deserialize, Serialize};

/// Step direction for engraved bar or score voice/part navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XrStepDir {
    Prev,
    Next,
}

impl XrStepDir {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prev => "prev",
            Self::Next => "next",
        }
    }
}

/// Recenter heading mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XrRecenterMode {
    Yaw,
    Gaze,
}

impl XrRecenterMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yaw => "yaw",
            Self::Gaze => "gaze",
        }
    }
}

/// Tone for a reaction ring flash at stand depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XrReactTone {
    Good,
    Neutral,
    Bad,
}

impl XrReactTone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Neutral => "neutral",
            Self::Bad => "bad",
        }
    }
}

/// Typed scene command matching `xr.capnp:XrCommand`.
///
/// No remote microphone-open variant exists; local hardware owns the mic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum XrCommand {
    Calm,
    Resume,
    ToggleCalm,
    Rec {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u32>,
    },
    Dist {
        step: u8,
    },
    Bpm {
        value: u16,
    },
    Bar {
        dir: XrStepDir,
    },
    Part {
        dir: XrStepDir,
    },
    Recenter {
        mode: XrRecenterMode,
    },
    React {
        tone: XrReactTone,
    },
    Whisper {
        target: String,
        text: String,
    },
    Choices {
        target: String,
        prompt: String,
        options: Vec<String>,
    },
    SendDraft,
    DiscardDraft,
    Quit,
}

impl XrCommand {
    /// Validate invariants enforced on both ends of `kaijutsu-xr`.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Dist { step } if !(1..=9).contains(step) => {
                Err(format!("dist step {step} is outside 1..=9"))
            }
            Self::Bpm { value } if !(30..=300).contains(value) => {
                Err(format!("bpm {value} is outside 30..=300"))
            }
            Self::Whisper { target, text }
                if target.trim().is_empty() || text.trim().is_empty() =>
            {
                Err("whisper requires non-empty target and text".into())
            }
            Self::Choices {
                target, options, ..
            } if target.trim().is_empty()
                || options.is_empty()
                || options.iter().all(|o| o.trim().is_empty()) =>
            {
                Err("choices requires non-empty target and at least one non-empty option".into())
            }
            _ => Ok(()),
        }
    }
}

/// Read-only headset scene snapshot matching `xr.capnp:SceneState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrSceneState {
    pub calm: bool,
    /// Panel distance on the headset's 1..=9 scale, not metres.
    pub distance_step: u8,
    /// Room tempo in BPM (30..=300; 0 = unknown).
    pub bpm: u16,
    /// Active engraved bar index (0 = unknown).
    pub active_bar: u32,
    /// Active score voice/part label (empty = unknown).
    pub active_part: String,
    /// Read-only mic state; only local headset controls toggle it.
    pub mic_open: bool,
    pub recording: bool,
    /// True while local `B` / `Esc` override holds the scene.
    pub local_hold_active: bool,
}

impl Default for XrSceneState {
    fn default() -> Self {
        Self {
            calm: false,
            distance_step: 6,
            bpm: 112,
            active_bar: 0,
            active_part: String::new(),
            mic_open: false,
            recording: false,
            local_hold_active: false,
        }
    }
}

/// Outcome reported by the headset (or server bridge on loss/timeout).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum XrCommandOutcome {
    Applied,
    /// Local `B` / `Esc` calm hold kept the scene unchanged.
    HeldLocal,
    /// Headset's local 2 s `AgentGate` coalesced/deferred the cue.
    GatedLocal,
    /// Invalid payload or command rejected by the headset.
    Rejected {
        reason: String,
    },
    /// Channel lost or headset could not confirm before deadline; never auto-retry.
    OutcomeUnknown,
}

impl XrCommandOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::HeldLocal => "held_local",
            Self::GatedLocal => "gated_local",
            Self::Rejected { .. } => "rejected",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// Full reply returned from a headset `applyCommand` round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrCommandReply {
    pub outcome: XrCommandOutcome,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<XrSceneState>,
}

impl XrCommandReply {
    pub fn applied(scene: Option<XrSceneState>) -> Self {
        Self {
            outcome: XrCommandOutcome::Applied,
            detail: String::new(),
            scene,
        }
    }

    pub fn held_local(detail: impl Into<String>, scene: Option<XrSceneState>) -> Self {
        Self {
            outcome: XrCommandOutcome::HeldLocal,
            detail: detail.into(),
            scene,
        }
    }

    pub fn gated_local(detail: impl Into<String>, scene: Option<XrSceneState>) -> Self {
        Self {
            outcome: XrCommandOutcome::GatedLocal,
            detail: detail.into(),
            scene,
        }
    }

    pub fn rejected(reason: impl Into<String>, scene: Option<XrSceneState>) -> Self {
        let reason = reason.into();
        Self {
            outcome: XrCommandOutcome::Rejected {
                reason: reason.clone(),
            },
            detail: reason,
            scene,
        }
    }

    pub fn outcome_unknown(detail: impl Into<String>) -> Self {
        Self {
            outcome: XrCommandOutcome::OutcomeUnknown,
            detail: detail.into(),
            scene: None,
        }
    }
}
