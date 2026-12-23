//! Unified action vocabulary for keyboard/FIFO, gamepad (including 1st-gen
//! Steam Controller in gamepad mode), and future 6DoF controllers.

/// High-level actions inside `kaijutsu-xr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XrAction {
    RecenterYaw,
    RecenterGaze,
    ToggleCalm,
    SetCalm(bool),
    ToggleMic,
    SendDraft,
    DiscardDraft,
    PrevBar,
    NextBar,
    PrevPart,
    NextPart,
    PushCloser,
    PushFarther,
    SetDist(u8),
    SetBpm(u16),
    ReactGood,
    ReactNeutral,
    ReactBad,
    ToggleRecord,
    Quit,
}

/// Abstract gamepad button set so mapping logic stays unit-testable without `gilrs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadButton {
    South,
    East,
    West,
    North,
    LeftBumper,
    RightBumper,
    DPadLeft,
    DPadRight,
    DPadUp,
    DPadDown,
    Select,
    Start,
}

/// Map a gamepad button press to an [`XrAction`] for gamepad + 3DoF mode.
pub fn map_gamepad_button(button: PadButton) -> Option<XrAction> {
    match button {
        PadButton::South => Some(XrAction::ReactGood),
        PadButton::East => Some(XrAction::ToggleCalm),
        PadButton::West => Some(XrAction::ToggleMic),
        PadButton::North => Some(XrAction::RecenterYaw),
        PadButton::LeftBumper => Some(XrAction::PrevPart),
        PadButton::RightBumper => Some(XrAction::NextPart),
        PadButton::DPadLeft => Some(XrAction::PrevBar),
        PadButton::DPadRight => Some(XrAction::NextBar),
        PadButton::DPadUp => Some(XrAction::PushCloser),
        PadButton::DPadDown => Some(XrAction::PushFarther),
        PadButton::Select => Some(XrAction::ToggleRecord),
        PadButton::Start => Some(XrAction::Quit),
    }
}

/// Parse one stdin/FIFO control line or single-key shortcut.
pub fn parse_control_line(raw: &str) -> Result<Option<XrAction>, String> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    match parts.as_slice() {
        ["recenter"] | ["r"] => Ok(Some(XrAction::RecenterYaw)),
        ["recenter", "gaze"] | ["R"] => Ok(Some(XrAction::RecenterGaze)),
        ["calm"] => Ok(Some(XrAction::SetCalm(true))),
        ["resume"] => Ok(Some(XrAction::SetCalm(false))),
        ["esc"] | ["escape"] => Ok(Some(XrAction::ToggleCalm)),
        ["mic"] | ["v"] => Ok(Some(XrAction::ToggleMic)),
        ["send"] => Ok(Some(XrAction::SendDraft)),
        ["discard"] => Ok(Some(XrAction::DiscardDraft)),
        ["prev"] | ["h"] => Ok(Some(XrAction::PrevBar)),
        ["next"] | ["l"] => Ok(Some(XrAction::NextBar)),
        ["part", "prev"] | ["["] => Ok(Some(XrAction::PrevPart)),
        ["part", "next"] | ["]"] => Ok(Some(XrAction::NextPart)),
        ["dist", "-"] | ["j"] => Ok(Some(XrAction::PushCloser)),
        ["dist", "+"] | ["k"] => Ok(Some(XrAction::PushFarther)),
        ["dist", val] => {
            let n: u8 = val
                .parse()
                .map_err(|_| format!("dist '{val}' must be a whole number 1..9, e.g. dist 5"))?;
            if !(1..=9).contains(&n) {
                return Err(format!("dist {n} is outside 1..9, e.g. dist 5"));
            }
            Ok(Some(XrAction::SetDist(n)))
        }
        ["bpm", val] => {
            let n: u16 = val
                .parse()
                .map_err(|_| format!("bpm '{val}' must be a number 30..300, e.g. bpm 112"))?;
            if !(30..=300).contains(&n) {
                return Err(format!("bpm {n} is outside 30..300, e.g. bpm 112"));
            }
            Ok(Some(XrAction::SetBpm(n)))
        }
        ["react", "good"] | ["1"] => Ok(Some(XrAction::ReactGood)),
        ["react", "neutral"] | ["2"] => Ok(Some(XrAction::ReactNeutral)),
        ["react", "bad"] | ["3"] => Ok(Some(XrAction::ReactBad)),
        ["rec"] | ["record"] => Ok(Some(XrAction::ToggleRecord)),
        ["quit"] | ["q"] => Ok(Some(XrAction::Quit)),
        _ => Err(format!(
            "unknown control line '{line}' (try: recenter, recenter gaze, calm, resume, mic, prev, next, part prev|next, dist 1..9, bpm 30..300, react good|neutral|bad, rec, quit)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keyboard_and_control_commands() {
        assert_eq!(parse_control_line("recenter").unwrap(), Some(XrAction::RecenterYaw));
        assert_eq!(parse_control_line("recenter gaze").unwrap(), Some(XrAction::RecenterGaze));
        assert_eq!(parse_control_line("dist 5").unwrap(), Some(XrAction::SetDist(5)));
        assert_eq!(parse_control_line("bpm 112").unwrap(), Some(XrAction::SetBpm(112)));
        assert_eq!(parse_control_line("v").unwrap(), Some(XrAction::ToggleMic));
        assert!(parse_control_line("dist 0").is_err());
        assert!(parse_control_line("bpm 5").is_err());
        assert!(parse_control_line("bogus").is_err());
    }

    #[test]
    fn maps_gamepad_buttons_for_3dof_control() {
        assert_eq!(map_gamepad_button(PadButton::West), Some(XrAction::ToggleMic));
        assert_eq!(map_gamepad_button(PadButton::North), Some(XrAction::RecenterYaw));
        assert_eq!(map_gamepad_button(PadButton::East), Some(XrAction::ToggleCalm));
        assert_eq!(map_gamepad_button(PadButton::South), Some(XrAction::ReactGood));
    }
}
