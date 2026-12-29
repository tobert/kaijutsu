//! Cap'n Proto conversions for `xr.capnp` <-> `kaijutsu_types::xr`.

use kaijutsu_types::{
    XrCommand, XrCommandOutcome, XrCommandReply, XrReactTone, XrRecenterMode, XrSceneState,
    XrStepDir,
};

use crate::{DecodeError, xr_capnp};

pub fn set_xr_step_dir(dir: XrStepDir) -> xr_capnp::StepDir {
    match dir {
        XrStepDir::Prev => xr_capnp::StepDir::Prev,
        XrStepDir::Next => xr_capnp::StepDir::Next,
    }
}

pub fn parse_xr_step_dir(dir: xr_capnp::StepDir) -> XrStepDir {
    match dir {
        xr_capnp::StepDir::Prev => XrStepDir::Prev,
        xr_capnp::StepDir::Next => XrStepDir::Next,
    }
}

pub fn set_xr_recenter_mode(mode: XrRecenterMode) -> xr_capnp::RecenterMode {
    match mode {
        XrRecenterMode::Yaw => xr_capnp::RecenterMode::Yaw,
        XrRecenterMode::Gaze => xr_capnp::RecenterMode::Gaze,
    }
}

pub fn parse_xr_recenter_mode(mode: xr_capnp::RecenterMode) -> XrRecenterMode {
    match mode {
        xr_capnp::RecenterMode::Yaw => XrRecenterMode::Yaw,
        xr_capnp::RecenterMode::Gaze => XrRecenterMode::Gaze,
    }
}

pub fn set_xr_react_tone(tone: XrReactTone) -> xr_capnp::ReactTone {
    match tone {
        XrReactTone::Good => xr_capnp::ReactTone::Good,
        XrReactTone::Neutral => xr_capnp::ReactTone::Neutral,
        XrReactTone::Bad => xr_capnp::ReactTone::Bad,
    }
}

pub fn parse_xr_react_tone(tone: xr_capnp::ReactTone) -> XrReactTone {
    match tone {
        xr_capnp::ReactTone::Good => XrReactTone::Good,
        xr_capnp::ReactTone::Neutral => XrReactTone::Neutral,
        xr_capnp::ReactTone::Bad => XrReactTone::Bad,
    }
}

pub fn set_xr_command(mut b: xr_capnp::xr_command::Builder<'_>, cmd: &XrCommand) {
    match cmd {
        XrCommand::Calm => b.set_calm(()),
        XrCommand::Resume => b.set_resume(()),
        XrCommand::ToggleCalm => b.set_toggle_calm(()),
        XrCommand::Rec { seconds } => {
            let mut rec = b.init_rec();
            if let Some(secs) = seconds {
                rec.set_seconds(*secs);
                rec.set_has_seconds(true);
            } else {
                rec.set_seconds(0);
                rec.set_has_seconds(false);
            }
        }
        XrCommand::Dist { step } => b.set_dist(*step),
        XrCommand::Bpm { value } => b.set_bpm(*value),
        XrCommand::Bar { dir } => b.set_bar(set_xr_step_dir(*dir)),
        XrCommand::Part { dir } => b.set_part(set_xr_step_dir(*dir)),
        XrCommand::Recenter { mode } => b.set_recenter(set_xr_recenter_mode(*mode)),
        XrCommand::React { tone } => b.set_react(set_xr_react_tone(*tone)),
        XrCommand::Whisper { target, text } => {
            let mut w = b.init_whisper();
            w.set_target(target);
            w.set_text(text);
        }
        XrCommand::Choices {
            target,
            prompt,
            options,
        } => {
            let mut c = b.init_choices();
            c.set_target(target);
            c.set_prompt(prompt);
            let mut list = c.init_options(options.len() as u32);
            for (i, opt) in options.iter().enumerate() {
                list.set(i as u32, opt.as_str());
            }
        }
        XrCommand::SendDraft => b.set_send_draft(()),
        XrCommand::DiscardDraft => b.set_discard_draft(()),
        XrCommand::Quit => b.set_quit(()),
    }
}

pub fn parse_xr_command(reader: xr_capnp::xr_command::Reader<'_>) -> Result<XrCommand, DecodeError> {
    use xr_capnp::xr_command::Which;
    let cmd = match reader.which()? {
        Which::Calm(()) => XrCommand::Calm,
        Which::Resume(()) => XrCommand::Resume,
        Which::ToggleCalm(()) => XrCommand::ToggleCalm,
        Which::Rec(rec) => {
            let rec = rec?;
            let seconds = rec.get_has_seconds().then(|| rec.get_seconds());
            XrCommand::Rec { seconds }
        }
        Which::Dist(step) => XrCommand::Dist { step },
        Which::Bpm(value) => XrCommand::Bpm { value },
        Which::Bar(dir) => XrCommand::Bar {
            dir: parse_xr_step_dir(dir?),
        },
        Which::Part(dir) => XrCommand::Part {
            dir: parse_xr_step_dir(dir?),
        },
        Which::Recenter(mode) => XrCommand::Recenter {
            mode: parse_xr_recenter_mode(mode?),
        },
        Which::React(tone) => XrCommand::React {
            tone: parse_xr_react_tone(tone?),
        },
        Which::Whisper(w) => {
            let w = w?;
            XrCommand::Whisper {
                target: w.get_target()?.to_str()?.to_owned(),
                text: w.get_text()?.to_str()?.to_owned(),
            }
        }
        Which::Choices(c) => {
            let c = c?;
            let target = c.get_target()?.to_str()?.to_owned();
            let prompt = c.get_prompt()?.to_str()?.to_owned();
            let opts = c.get_options()?;
            let mut options = Vec::with_capacity(opts.len() as usize);
            for item in opts.iter() {
                options.push(item?.to_str()?.to_owned());
            }
            XrCommand::Choices {
                target,
                prompt,
                options,
            }
        }
        Which::SendDraft(()) => XrCommand::SendDraft,
        Which::DiscardDraft(()) => XrCommand::DiscardDraft,
        Which::Quit(()) => XrCommand::Quit,
    };
    Ok(cmd)
}

pub fn set_xr_scene_state(mut b: xr_capnp::scene_state::Builder<'_>, scene: &XrSceneState) {
    b.set_calm(scene.calm);
    b.set_distance_step(scene.distance_step);
    b.set_bpm(scene.bpm);
    b.set_active_bar(scene.active_bar);
    b.set_active_part(&scene.active_part);
    b.set_mic_open(scene.mic_open);
    b.set_recording(scene.recording);
    b.set_local_hold_active(scene.local_hold_active);
}

pub fn parse_xr_scene_state(
    reader: xr_capnp::scene_state::Reader<'_>,
) -> Result<XrSceneState, DecodeError> {
    Ok(XrSceneState {
        calm: reader.get_calm(),
        distance_step: reader.get_distance_step(),
        bpm: reader.get_bpm(),
        active_bar: reader.get_active_bar(),
        active_part: reader.get_active_part()?.to_str()?.to_owned(),
        mic_open: reader.get_mic_open(),
        recording: reader.get_recording(),
        local_hold_active: reader.get_local_hold_active(),
    })
}

pub fn set_xr_command_reply(
    mut b: xr_capnp::xr_command_outcome::Builder<'_>,
    reply: &XrCommandReply,
) {
    let kind = match &reply.outcome {
        XrCommandOutcome::Applied => xr_capnp::XrCommandOutcomeKind::Applied,
        XrCommandOutcome::HeldLocal => xr_capnp::XrCommandOutcomeKind::HeldLocal,
        XrCommandOutcome::GatedLocal => xr_capnp::XrCommandOutcomeKind::GatedLocal,
        XrCommandOutcome::Rejected { .. } => xr_capnp::XrCommandOutcomeKind::Rejected,
        XrCommandOutcome::OutcomeUnknown => xr_capnp::XrCommandOutcomeKind::OutcomeUnknown,
    };
    b.set_kind(kind);
    let detail = match &reply.outcome {
        XrCommandOutcome::Rejected { reason } if reply.detail.is_empty() => reason.as_str(),
        _ => reply.detail.as_str(),
    };
    b.set_detail(detail);
    if let Some(scene) = &reply.scene {
        set_xr_scene_state(b.init_scene(), scene);
    }
}

pub fn parse_xr_command_reply(
    reader: xr_capnp::xr_command_outcome::Reader<'_>,
) -> Result<XrCommandReply, DecodeError> {
    let detail = reader.get_detail()?.to_str()?.to_owned();
    let outcome = match reader.get_kind()? {
        xr_capnp::XrCommandOutcomeKind::Applied => XrCommandOutcome::Applied,
        xr_capnp::XrCommandOutcomeKind::HeldLocal => XrCommandOutcome::HeldLocal,
        xr_capnp::XrCommandOutcomeKind::GatedLocal => XrCommandOutcome::GatedLocal,
        xr_capnp::XrCommandOutcomeKind::Rejected => XrCommandOutcome::Rejected {
            reason: detail.clone(),
        },
        xr_capnp::XrCommandOutcomeKind::OutcomeUnknown => XrCommandOutcome::OutcomeUnknown,
    };
    let scene = if reader.has_scene() {
        Some(parse_xr_scene_state(reader.get_scene()?)?)
    } else {
        None
    };
    Ok(XrCommandReply {
        outcome,
        detail,
        scene,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip_cmd(cmd: &XrCommand) -> XrCommand {
        let mut msg = capnp::message::Builder::new_default();
        let b = msg.init_root::<xr_capnp::xr_command::Builder<'_>>();
        set_xr_command(b, cmd);
        let reader = msg
            .get_root_as_reader::<xr_capnp::xr_command::Reader<'_>>()
            .unwrap();
        parse_xr_command(reader).unwrap()
    }

    #[test]
    fn xr_command_and_reply_round_trip() {
        let cases = [
            XrCommand::Calm,
            XrCommand::Resume,
            XrCommand::ToggleCalm,
            XrCommand::Rec { seconds: Some(12) },
            XrCommand::Rec { seconds: None },
            XrCommand::Dist { step: 7 },
            XrCommand::Bpm { value: 120 },
            XrCommand::Bar { dir: XrStepDir::Next },
            XrCommand::Part { dir: XrStepDir::Prev },
            XrCommand::Recenter { mode: XrRecenterMode::Gaze },
            XrCommand::React { tone: XrReactTone::Good },
            XrCommand::Whisper { target: "astra".into(), text: "bar 4 ready".into() },
            XrCommand::Choices {
                target: "astra".into(),
                prompt: "Next?".into(),
                options: vec!["Build".into(), "Drop".into()],
            },
            XrCommand::SendDraft,
            XrCommand::DiscardDraft,
            XrCommand::Quit,
        ];
        for cmd in &cases {
            assert_eq!(&round_trip_cmd(cmd), cmd);
        }

        let scene = XrSceneState {
            calm: true,
            distance_step: 5,
            bpm: 112,
            active_bar: 12,
            active_part: "V1".into(),
            mic_open: false,
            recording: true,
            local_hold_active: true,
        };
        let replies = [
            XrCommandReply::applied(Some(scene.clone())),
            XrCommandReply::held_local("calm active", Some(scene.clone())),
            XrCommandReply::gated_local("2s gate", Some(scene)),
            XrCommandReply::rejected("bad dist", None),
            XrCommandReply::outcome_unknown("timed out"),
        ];
        for reply in &replies {
            let mut msg = capnp::message::Builder::new_default();
            let b = msg.init_root::<xr_capnp::xr_command_outcome::Builder<'_>>();
            set_xr_command_reply(b, reply);
            let r = msg
                .get_root_as_reader::<xr_capnp::xr_command_outcome::Reader<'_>>()
                .unwrap();
            assert_eq!(&parse_xr_command_reply(r).unwrap(), reply);
        }
    }
}
