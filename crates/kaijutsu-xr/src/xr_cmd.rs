//! Typed control command vocabulary for `kaijutsu-xr`, matching
//! `xr.capnp:XrCommand`. Remote commands ride the `kaijutsu-xr` SSH subsystem.
//! Local hardware (`B` / `Esc`) and the 2 s `AgentGate` always win, and there
//! is no remote microphone-open command.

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

#[cfg(test)]
mod tests {
    use super::*;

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
