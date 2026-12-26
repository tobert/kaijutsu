//! Versioned `xr-cmd/1` control mini-protocol carried inside Kaijutsu context
//! blocks so remote agents (e.g. `xr-helper`) drive the full headset control
//! surface without growing `kaijutsu.capnp`.
//!
//! Safety policy lives in the character's system message and `authority.toml`
//! rather than brittle client-side blocklists; local hardware (`B` / `Esc`)
//! always remains an immediate physical override.

use serde::{Deserialize, Serialize};

use crate::input::XrAction;

/// Supported protocol version tag.
pub const XR_CMD_VERSION: u32 = 1;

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
    Mic,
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
        XrCmdPayload::Mic => XrCommand::Action(XrAction::ToggleMic),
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
        let (id, cmd) = parse_xr_cmd(r#"{"v":1,"id":"c1","cmd":"calm"}"#).unwrap();
        assert_eq!(id.as_deref(), Some("c1"));
        assert_eq!(cmd, XrCommand::Action(XrAction::SetCalm(true)));

        let (_, cmd) = parse_xr_cmd(r#"{"v":1,"cmd":"resume"}"#).unwrap();
        assert_eq!(cmd, XrCommand::Action(XrAction::SetCalm(false)));

        let (_, cmd) = parse_xr_cmd(r#"{"v":1,"cmd":"rec","seconds":8}"#).unwrap();
        assert_eq!(cmd, XrCommand::ToggleRecord { seconds: Some(8) });

        let (_, cmd) = parse_xr_cmd(r#"{"v":1,"cmd":"dist","step":7}"#).unwrap();
        assert_eq!(cmd, XrCommand::Action(XrAction::SetDist(7)));

        let (_, cmd) = parse_xr_cmd(
            r#"{"v":1,"cmd":"whisper","target":"astra","text":"bar 12 ready"}"#,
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
            r#"{"v":1,"cmd":"choices","target":"astra","prompt":"Next?","options":["Build","Drop"]}"#,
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
    fn rejects_bad_version_and_out_of_range_values() {
        assert!(parse_xr_cmd(r#"{"v":2,"cmd":"calm"}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":1,"cmd":"dist","step":0}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":1,"cmd":"bpm","value":10}"#).is_err());
        assert!(parse_xr_cmd(r#"{"v":1,"cmd":"whisper","target":"astra","text":""}"#).is_err());
    }
}
