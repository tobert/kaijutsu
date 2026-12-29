//! Typed control command vocabulary for `kaijutsu-xr`, matching
//! `xr.capnp:XrCommand` (protocol v2, `XR_WIRE_VERSION = 2`).
//!
//! Block-stuffed `xr-cmd/1` JSON envelopes are retired in protocol v2; remote
//! commands ride the dedicated `kaijutsu-xr` SSH subsystem. Local hardware
//! (`B` / `Esc`) and the 2 s `AgentGate` always win, and there is no remote
//! microphone-open command.

use serde::{Deserialize, Serialize};

use crate::gate::{AgentGate, CALM_SECS_DEFAULT};
use crate::input::XrAction;
use kaijutsu_types::{
    XrCommand as WireXrCommand, XrCommandReply, XrReactTone, XrRecenterMode, XrSceneState,
    XrStepDir,
};

/// Convert a typed `kaijutsu_types::XrCommand` received over `kaijutsu-xr`
/// into the local headset action/cue representation.
pub fn from_wire_command(cmd: &WireXrCommand) -> Result<XrCommand, String> {
    cmd.validate()?;
    Ok(match cmd {
        WireXrCommand::Calm => XrCommand::Action(XrAction::SetCalm(true)),
        WireXrCommand::Resume => XrCommand::Action(XrAction::SetCalm(false)),
        WireXrCommand::ToggleCalm => XrCommand::Action(XrAction::ToggleCalm),
        WireXrCommand::Rec { seconds } => XrCommand::ToggleRecord { seconds: *seconds },
        WireXrCommand::Dist { step } => XrCommand::Action(XrAction::SetDist(*step)),
        WireXrCommand::Bpm { value } => XrCommand::Action(XrAction::SetBpm(*value)),
        WireXrCommand::Bar { dir: XrStepDir::Prev } => XrCommand::Action(XrAction::PrevBar),
        WireXrCommand::Bar { dir: XrStepDir::Next } => XrCommand::Action(XrAction::NextBar),
        WireXrCommand::Part { dir: XrStepDir::Prev } => XrCommand::Action(XrAction::PrevPart),
        WireXrCommand::Part { dir: XrStepDir::Next } => XrCommand::Action(XrAction::NextPart),
        WireXrCommand::Recenter { mode: XrRecenterMode::Yaw } => {
            XrCommand::Action(XrAction::RecenterYaw)
        }
        WireXrCommand::Recenter { mode: XrRecenterMode::Gaze } => {
            XrCommand::Action(XrAction::RecenterGaze)
        }
        WireXrCommand::React { tone: XrReactTone::Good } => XrCommand::Action(XrAction::ReactGood),
        WireXrCommand::React { tone: XrReactTone::Neutral } => {
            XrCommand::Action(XrAction::ReactNeutral)
        }
        WireXrCommand::React { tone: XrReactTone::Bad } => XrCommand::Action(XrAction::ReactBad),
        WireXrCommand::SendDraft => XrCommand::Action(XrAction::SendDraft),
        WireXrCommand::DiscardDraft => XrCommand::Action(XrAction::DiscardDraft),
        WireXrCommand::Whisper { target, text } => XrCommand::Whisper {
            target: target.clone(),
            text: text.clone(),
        },
        WireXrCommand::Choices {
            target,
            prompt,
            options,
        } => XrCommand::Choices {
            target: target.clone(),
            prompt: prompt.clone(),
            options: options.clone(),
        },
        WireXrCommand::Quit => XrCommand::Action(XrAction::Quit),
    })
}

/// Local headset safety gate for remote `kaijutsu-xr` commands.
///
/// Enforces:
/// - Payload validation (`Rejected`)
/// - Local `B` / `Esc` calm hold override (`HeldLocal`)
/// - 2 s `AgentGate` rate limit (`GatedLocal`)
/// - Read-only `SceneState` inspection (`mic_open` is never mutated remotely)
#[derive(Debug)]
pub struct HeadsetCommandGate {
    gate: AgentGate,
    scene: XrSceneState,
}

impl Default for HeadsetCommandGate {
    fn default() -> Self {
        Self::new(XrSceneState::default())
    }
}

impl HeadsetCommandGate {
    pub fn new(scene: XrSceneState) -> Self {
        Self {
            gate: AgentGate::new(),
            scene,
        }
    }

    /// Snapshot the current read-only `SceneState`.
    pub fn inspect(&self, now_secs: f64) -> XrSceneState {
        let mut s = self.scene.clone();
        if s.local_hold_active && self.gate.held_for(now_secs) <= 0.0 {
            s.local_hold_active = false;
            s.calm = false;
        }
        s
    }

    /// True if either local calm hold or remote calm is currently active.
    pub fn is_calm(&self, now_secs: f64) -> bool {
        self.inspect(now_secs).calm
    }

    /// Seconds remaining on an active local calm hold.
    pub fn held_for(&self, now_secs: f64) -> f64 {
        if self.scene.local_hold_active {
            self.gate.held_for(now_secs)
        } else {
            0.0
        }
    }

    /// Expire an elapsed local calm hold; returns `true` when calm just cleared.
    pub fn expire_calm_if_elapsed(&mut self, now_secs: f64) -> bool {
        if self.scene.local_hold_active && self.gate.held_for(now_secs) <= 0.0 {
            self.scene.local_hold_active = false;
            self.scene.calm = false;
            true
        } else {
            false
        }
    }

    /// Synchronize local scene state updates (distance, BPM, mic, recording)
    /// into the authoritative gate snapshot.
    pub fn set_local_dist(&mut self, step: u8) {
        self.scene.distance_step = step.clamp(1, 9);
    }

    pub fn set_local_bpm(&mut self, bpm: u16) {
        self.scene.bpm = bpm.clamp(30, 300);
    }

    pub fn set_local_recording(&mut self, recording: bool) {
        self.scene.recording = recording;
    }

    pub fn set_local_mic_open(&mut self, mic_open: bool) {
        self.scene.mic_open = mic_open;
    }

    /// Engage or release the local wearer `B` / `Esc` calm hold.
    /// Local hardware input always overrides remote commands.
    pub fn set_local_calm_hold(&mut self, now_secs: f64, active: bool) {
        self.scene.local_hold_active = active;
        self.scene.calm = active;
        if active {
            self.gate.calm(now_secs, CALM_SECS_DEFAULT);
        } else {
            self.gate.resume();
        }
    }

    /// Evaluate one remote `XrCommand` from `kaijutsu-xr`.
    /// Returns the wire outcome reply plus the validated command to forward
    /// to the render loop when applied.
    pub fn apply_remote(
        &mut self,
        now_secs: f64,
        cmd: &WireXrCommand,
    ) -> (XrCommandReply, Option<WireXrCommand>) {
        if let Err(reason) = cmd.validate() {
            return (
                XrCommandReply::rejected(reason, Some(self.inspect(now_secs))),
                None,
            );
        }
        if self.scene.local_hold_active {
            if self.gate.held_for(now_secs) > 0.0 {
                return (
                    XrCommandReply::held_local(
                        "local B/Esc calm hold overrides remote commands",
                        Some(self.inspect(now_secs)),
                    ),
                    None,
                );
            }
            self.scene.local_hold_active = false;
            self.scene.calm = false;
        }

        self.gate.begin_batch();
        if let Err(detail) = self.gate.check(now_secs, false) {
            return (
                XrCommandReply::gated_local(detail, Some(self.inspect(now_secs))),
                None,
            );
        }

        match cmd {
            WireXrCommand::Calm => {
                self.scene.calm = true;
            }
            WireXrCommand::Resume => {
                self.scene.calm = false;
            }
            WireXrCommand::ToggleCalm => {
                self.scene.calm = !self.scene.calm;
            }
            WireXrCommand::Rec { .. } => {
                self.scene.recording = !self.scene.recording;
            }
            WireXrCommand::Dist { step } => {
                self.scene.distance_step = *step;
            }
            WireXrCommand::Bpm { value } => {
                self.scene.bpm = *value;
            }
            _ => {}
        }

        (
            XrCommandReply::applied(Some(self.inspect(now_secs))),
            Some(cmd.clone()),
        )
    }
}

/// Supported protocol version tag (matches `kaijutsu_types::XR_WIRE_VERSION`).
pub const XR_CMD_VERSION: u32 = 2;

/// Raw JSON envelope carried over an `xr-helper` context block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrCmdEnvelope {
    pub v: u32,
    /// Optional monotonic sequence/block identifier for idempotent replay safety.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub payload: XrCmdPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecenterMode {
    Yaw,
    Gaze,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactTone {
    Good,
    Neutral,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepDir {
    Prev,
    Next,
}

/// Full `xr-cmd/1` payload set, mapping cleanly onto [`XrAction`] plus
/// buddy thought-bubble cues (`whisper`, `choices`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum XrCmdPayload {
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
        dir: StepDir,
    },
    Part {
        dir: StepDir,
    },
    Recenter {
        #[serde(default)]
        mode: Option<RecenterMode>,
    },
    React {
        kind: ReactTone,
    },
    SendDraft,
    DiscardDraft,
    Whisper {
        target: String,
        text: String,
    },
    Choices {
        target: String,
        prompt: String,
        options: Vec<String>,
    },
    Quit,
}

/// Parsed, validated command ready for the render loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XrCommand {
    Action(XrAction),
    ToggleRecord {
        seconds: Option<u32>,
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
}

/// Parse and validate one JSON `xr-cmd/1` envelope.
pub fn parse_xr_cmd(raw: &str) -> Result<(Option<String>, XrCommand), String> {
    let env: XrCmdEnvelope =
        serde_json::from_str(raw).map_err(|e| format!("invalid xr-cmd JSON: {e}"))?;
    if env.v != XR_CMD_VERSION {
        return Err(format!(
            "unsupported xr-cmd version {} (expected {XR_CMD_VERSION})",
            env.v
        ));
    }
    let cmd = match env.payload {
        XrCmdPayload::Calm => XrCommand::Action(XrAction::SetCalm(true)),
        XrCmdPayload::Resume => XrCommand::Action(XrAction::SetCalm(false)),
        XrCmdPayload::ToggleCalm => XrCommand::Action(XrAction::ToggleCalm),
        XrCmdPayload::Rec { seconds } => XrCommand::ToggleRecord { seconds },
        XrCmdPayload::Dist { step } => {
            if !(1..=9).contains(&step) {
                return Err(format!("xr-cmd dist step {step} is outside 1..=9"));
            }
            XrCommand::Action(XrAction::SetDist(step))
        }
        XrCmdPayload::Bpm { value } => {
            if !(30..=300).contains(&value) {
                return Err(format!("xr-cmd bpm {value} is outside 30..=300"));
            }
            XrCommand::Action(XrAction::SetBpm(value))
        }
        XrCmdPayload::Bar { dir: StepDir::Prev } => XrCommand::Action(XrAction::PrevBar),
        XrCmdPayload::Bar { dir: StepDir::Next } => XrCommand::Action(XrAction::NextBar),
        XrCmdPayload::Part { dir: StepDir::Prev } => XrCommand::Action(XrAction::PrevPart),
        XrCmdPayload::Part { dir: StepDir::Next } => XrCommand::Action(XrAction::NextPart),
        XrCmdPayload::Recenter {
            mode: Some(RecenterMode::Gaze),
        } => XrCommand::Action(XrAction::RecenterGaze),
        XrCmdPayload::Recenter { .. } => XrCommand::Action(XrAction::RecenterYaw),
        XrCmdPayload::React {
            kind: ReactTone::Good,
        } => XrCommand::Action(XrAction::ReactGood),
        XrCmdPayload::React {
            kind: ReactTone::Neutral,
        } => XrCommand::Action(XrAction::ReactNeutral),
        XrCmdPayload::React {
            kind: ReactTone::Bad,
        } => XrCommand::Action(XrAction::ReactBad),
        XrCmdPayload::SendDraft => XrCommand::Action(XrAction::SendDraft),
        XrCmdPayload::DiscardDraft => XrCommand::Action(XrAction::DiscardDraft),
        XrCmdPayload::Whisper { target, text } => {
            if target.trim().is_empty() || text.trim().is_empty() {
                return Err("xr-cmd whisper requires non-empty target and text".into());
            }
            XrCommand::Whisper { target, text }
        }
        XrCmdPayload::Choices {
            target,
            prompt,
            options,
        } => {
            if target.trim().is_empty() || options.is_empty() {
                return Err("xr-cmd choices requires non-empty target and options".into());
            }
            XrCommand::Choices {
                target,
                prompt,
                options,
            }
        }
        XrCmdPayload::Quit => XrCommand::Action(XrAction::Quit),
    };
    Ok((env.id, cmd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_and_thought_bubble_commands() {
        let (id, cmd) = parse_xr_cmd(r#"{"v":2,"id":"c1","cmd":"calm"}"#).unwrap();
        assert_eq!(id.as_deref(), Some("c1"));
        assert_eq!(cmd, XrCommand::Action(XrAction::SetCalm(true)));

        let (_, cmd) = parse_xr_cmd(r#"{"v":2,"cmd":"resume"}"#).unwrap();
        assert_eq!(cmd, XrCommand::Action(XrAction::SetCalm(false)));

        let (_, cmd) = parse_xr_cmd(r#"{"v":2,"cmd":"rec","seconds":8}"#).unwrap();
        assert_eq!(cmd, XrCommand::ToggleRecord { seconds: Some(8) });

        let (_, cmd) = parse_xr_cmd(r#"{"v":2,"cmd":"dist","step":7}"#).unwrap();
        assert_eq!(cmd, XrCommand::Action(XrAction::SetDist(7)));

        let (_, cmd) = parse_xr_cmd(
            r#"{"v":2,"cmd":"whisper","target":"astra","text":"bar 12 ready"}"#,
        )
        .unwrap();
        assert_eq!(
            cmd,
            XrCommand::Whisper {
                target: "astra".into(),
                text: "bar 12 ready".into(),
            }
        );

        let (_, cmd) = parse_xr_cmd(
            r#"{"v":2,"cmd":"choices","target":"astra","prompt":"Next?","options":["Build","Drop"]}"#,
        )
        .unwrap();
        assert_eq!(
            cmd,
            XrCommand::Choices {
                target: "astra".into(),
                prompt: "Next?".into(),
                options: vec!["Build".into(), "Drop".into()],
            }
        );
    }

    #[test]
    fn rejects_bad_version_remote_mic_and_out_of_range_values() {
        assert!(parse_xr_cmd(r#"{"v":1,"cmd":"calm"}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":2,"cmd":"mic"}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":2,"cmd":"dist","step":0}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":2,"cmd":"bpm","value":10}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":2,"cmd":"whisper","target":"astra","text":""}"#).is_err());
    }

    #[test]
    fn headset_command_gate_enforces_local_calm_hold_agent_gate_and_validation() {
        use kaijutsu_types::XrCommandOutcome;

        let mut gate = HeadsetCommandGate::default();
        let (rep, fwd) = gate.apply_remote(10.0, &WireXrCommand::Dist { step: 7 });
        assert_eq!(rep.outcome, XrCommandOutcome::Applied);
        assert_eq!(rep.scene.as_ref().unwrap().distance_step, 7);
        assert!(fwd.is_some());

        // Within 2 s AgentGate window -> GatedLocal, scene unchanged.
        let (rep, fwd) = gate.apply_remote(10.5, &WireXrCommand::Dist { step: 3 });
        assert_eq!(rep.outcome, XrCommandOutcome::GatedLocal);
        assert_eq!(rep.scene.as_ref().unwrap().distance_step, 7);
        assert!(fwd.is_none());

        // Invalid payload -> Rejected.
        let (rep, fwd) = gate.apply_remote(15.0, &WireXrCommand::Dist { step: 0 });
        assert!(matches!(rep.outcome, XrCommandOutcome::Rejected { .. }));
        assert!(fwd.is_none());

        // Local B/Esc calm hold overrides even remote Resume.
        gate.set_local_calm_hold(16.0, true);
        let (rep, fwd) = gate.apply_remote(20.0, &WireXrCommand::Resume);
        assert_eq!(rep.outcome, XrCommandOutcome::HeldLocal);
        assert!(rep.scene.as_ref().unwrap().local_hold_active);
        assert!(fwd.is_none());

        // Release local hold -> remote commands work again.
        gate.set_local_calm_hold(21.0, false);
        let (rep, fwd) = gate.apply_remote(22.0, &WireXrCommand::Bpm { value: 128 });
        assert_eq!(rep.outcome, XrCommandOutcome::Applied);
        assert_eq!(rep.scene.as_ref().unwrap().bpm, 128);
        assert!(fwd.is_some());
    }
}
