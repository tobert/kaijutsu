//! Marshalling between `kaijutsu_types::surface` and `surface.capnp`.

use kaijutsu_types::{
    SurfaceBrightnessMode, SurfaceCommand, SurfaceCommandOutcome, SurfaceCommandReply,
    SurfaceDisplayUpdate, SurfaceHello, SurfaceKind, SurfaceMode, SurfacePageTarget,
    SurfaceReadingMode, SurfaceRecordCommand, SurfaceRecordStopAction, SurfaceState,
};

use crate::{DecodeError, surface_capnp};

pub fn set_surface_kind(kind: SurfaceKind) -> surface_capnp::SurfaceKind {
    match kind {
        SurfaceKind::Stand => surface_capnp::SurfaceKind::Stand,
        SurfaceKind::Tablet => surface_capnp::SurfaceKind::Tablet,
        SurfaceKind::Display => surface_capnp::SurfaceKind::Display,
        SurfaceKind::Other => surface_capnp::SurfaceKind::Other,
    }
}

pub fn parse_surface_kind(kind: surface_capnp::SurfaceKind) -> SurfaceKind {
    match kind {
        surface_capnp::SurfaceKind::Stand => SurfaceKind::Stand,
        surface_capnp::SurfaceKind::Tablet => SurfaceKind::Tablet,
        surface_capnp::SurfaceKind::Display => SurfaceKind::Display,
        surface_capnp::SurfaceKind::Other => SurfaceKind::Other,
    }
}

pub fn set_surface_mode(mode: SurfaceMode) -> surface_capnp::SurfaceMode {
    match mode {
        SurfaceMode::Chat => surface_capnp::SurfaceMode::Chat,
        SurfaceMode::StandMusic => surface_capnp::SurfaceMode::StandMusic,
        SurfaceMode::StandWatch => surface_capnp::SurfaceMode::StandWatch,
        SurfaceMode::Contexts => surface_capnp::SurfaceMode::Contexts,
        SurfaceMode::Ledger => surface_capnp::SurfaceMode::Ledger,
        SurfaceMode::Background => surface_capnp::SurfaceMode::Background,
    }
}

pub fn parse_surface_mode(mode: surface_capnp::SurfaceMode) -> SurfaceMode {
    match mode {
        surface_capnp::SurfaceMode::Chat => SurfaceMode::Chat,
        surface_capnp::SurfaceMode::StandMusic => SurfaceMode::StandMusic,
        surface_capnp::SurfaceMode::StandWatch => SurfaceMode::StandWatch,
        surface_capnp::SurfaceMode::Contexts => SurfaceMode::Contexts,
        surface_capnp::SurfaceMode::Ledger => SurfaceMode::Ledger,
        surface_capnp::SurfaceMode::Background => SurfaceMode::Background,
    }
}

pub fn set_surface_reading_mode(mode: SurfaceReadingMode) -> surface_capnp::SurfaceReadingMode {
    match mode {
        SurfaceReadingMode::Off => surface_capnp::SurfaceReadingMode::Off,
        SurfaceReadingMode::Color => surface_capnp::SurfaceReadingMode::Color,
        SurfaceReadingMode::BlackWhite => surface_capnp::SurfaceReadingMode::BlackWhite,
    }
}

pub fn parse_surface_reading_mode(mode: surface_capnp::SurfaceReadingMode) -> SurfaceReadingMode {
    match mode {
        surface_capnp::SurfaceReadingMode::Off => SurfaceReadingMode::Off,
        surface_capnp::SurfaceReadingMode::Color => SurfaceReadingMode::Color,
        surface_capnp::SurfaceReadingMode::BlackWhite => SurfaceReadingMode::BlackWhite,
    }
}

pub fn set_surface_brightness_mode(
    mode: SurfaceBrightnessMode,
) -> surface_capnp::SurfaceBrightnessMode {
    match mode {
        SurfaceBrightnessMode::Auto => surface_capnp::SurfaceBrightnessMode::Auto,
        SurfaceBrightnessMode::Dim => surface_capnp::SurfaceBrightnessMode::Dim,
        SurfaceBrightnessMode::Medium => surface_capnp::SurfaceBrightnessMode::Medium,
        SurfaceBrightnessMode::Bright => surface_capnp::SurfaceBrightnessMode::Bright,
        SurfaceBrightnessMode::Max => surface_capnp::SurfaceBrightnessMode::Max,
    }
}

pub fn parse_surface_brightness_mode(
    mode: surface_capnp::SurfaceBrightnessMode,
) -> SurfaceBrightnessMode {
    match mode {
        surface_capnp::SurfaceBrightnessMode::Auto => SurfaceBrightnessMode::Auto,
        surface_capnp::SurfaceBrightnessMode::Dim => SurfaceBrightnessMode::Dim,
        surface_capnp::SurfaceBrightnessMode::Medium => SurfaceBrightnessMode::Medium,
        surface_capnp::SurfaceBrightnessMode::Bright => SurfaceBrightnessMode::Bright,
        surface_capnp::SurfaceBrightnessMode::Max => SurfaceBrightnessMode::Max,
    }
}

pub fn set_record_stop_action(action: SurfaceRecordStopAction) -> surface_capnp::RecordStopAction {
    match action {
        SurfaceRecordStopAction::Save => surface_capnp::RecordStopAction::Save,
        SurfaceRecordStopAction::Send => surface_capnp::RecordStopAction::Send,
        SurfaceRecordStopAction::Discard => surface_capnp::RecordStopAction::Discard,
    }
}

pub fn parse_record_stop_action(
    action: surface_capnp::RecordStopAction,
) -> SurfaceRecordStopAction {
    match action {
        surface_capnp::RecordStopAction::Save => SurfaceRecordStopAction::Save,
        surface_capnp::RecordStopAction::Send => SurfaceRecordStopAction::Send,
        surface_capnp::RecordStopAction::Discard => SurfaceRecordStopAction::Discard,
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn set_surface_state(mut b: surface_capnp::surface_state::Builder<'_>, state: &SurfaceState) {
    b.set_mode(set_surface_mode(state.mode));
    b.set_context_id(state.context_id.as_deref().unwrap_or(""));
    b.set_context_label(state.context_label.as_deref().unwrap_or(""));
    b.set_active_chart_key(state.active_chart_key.as_deref().unwrap_or(""));
    b.set_active_chart_title(state.active_chart_title.as_deref().unwrap_or(""));
    b.set_active_part(state.active_part.as_deref().unwrap_or(""));
    b.set_current_page(state.current_page);
    b.set_total_pages(state.total_pages);
    b.set_pinned(state.pinned);
    b.set_staff_scale_pct(state.staff_scale_pct);
    b.set_reading_mode(set_surface_reading_mode(state.reading_mode));
    b.set_brightness_mode(set_surface_brightness_mode(state.brightness_mode));
    b.set_audio_monitor_enabled(state.audio_monitor_enabled);
    b.set_remote_mic_armed(state.remote_mic_armed);
    b.set_recording(state.recording);
    b.set_battery_pct(state.battery_pct);
    b.set_charging(state.charging);
    b.set_display_hz(state.display_hz);
}

pub fn parse_surface_state(
    reader: surface_capnp::surface_state::Reader<'_>,
) -> Result<SurfaceState, DecodeError> {
    let raw_battery = reader.get_battery_pct();
    let battery_pct = if raw_battery < 0 {
        -1
    } else {
        raw_battery.min(100)
    };
    let staff_scale_pct = match reader.get_staff_scale_pct() {
        0 => 105,
        s => s.clamp(50, 200),
    };
    let display_hz = match reader.get_display_hz() {
        0 => 60,
        hz => hz.clamp(15, 240),
    };
    Ok(SurfaceState {
        mode: parse_surface_mode(reader.get_mode()?),
        context_id: non_empty(reader.get_context_id()?.to_str()?),
        context_label: non_empty(reader.get_context_label()?.to_str()?),
        active_chart_key: non_empty(reader.get_active_chart_key()?.to_str()?),
        active_chart_title: non_empty(reader.get_active_chart_title()?.to_str()?),
        active_part: non_empty(reader.get_active_part()?.to_str()?),
        current_page: reader.get_current_page(),
        total_pages: reader.get_total_pages(),
        pinned: reader.get_pinned(),
        staff_scale_pct,
        reading_mode: parse_surface_reading_mode(reader.get_reading_mode()?),
        brightness_mode: parse_surface_brightness_mode(reader.get_brightness_mode()?),
        audio_monitor_enabled: reader.get_audio_monitor_enabled(),
        remote_mic_armed: reader.get_remote_mic_armed(),
        recording: reader.get_recording(),
        battery_pct,
        charging: reader.get_charging(),
        display_hz,
    })
}

pub fn set_surface_hello(mut b: surface_capnp::surface_hello::Builder<'_>, hello: &SurfaceHello) {
    b.set_instance(&hello.instance);
    b.set_kind(set_surface_kind(hello.kind));
    b.set_label(&hello.label);
    {
        let mut list = b.reborrow().init_initial_aliases(hello.initial_aliases.len() as u32);
        for (idx, alias) in hello.initial_aliases.iter().enumerate() {
            list.set(idx as u32, alias);
        }
    }
    set_surface_state(b.init_initial_state(), &hello.initial_state);
}

pub fn parse_surface_hello(
    reader: surface_capnp::surface_hello::Reader<'_>,
) -> Result<SurfaceHello, DecodeError> {
    let mut initial_aliases = Vec::new();
    for item in reader.get_initial_aliases()? {
        if let Some(a) = non_empty(item?.to_str()?) {
            initial_aliases.push(a);
        }
    }
    let initial_state = if reader.has_initial_state() {
        parse_surface_state(reader.get_initial_state()?)?
    } else {
        SurfaceState::default()
    };
    Ok(SurfaceHello {
        instance: reader.get_instance()?.to_str()?.to_string(),
        kind: parse_surface_kind(reader.get_kind()?),
        label: reader.get_label()?.to_str()?.to_string(),
        initial_aliases,
        initial_state,
    })
}

pub fn set_surface_command(
    mut b: surface_capnp::surface_command::Builder<'_>,
    cmd: &SurfaceCommand,
) {
    match cmd {
        SurfaceCommand::OpenContext { target } => b.set_open_context(target),
        SurfaceCommand::SelectChart { chart_key, force } => {
            let mut c = b.init_select_chart();
            c.set_chart_key(chart_key);
            c.set_force(*force);
        }
        SurfaceCommand::SelectPart { voice_id } => b.set_select_part(voice_id),
        SurfaceCommand::TurnPage { target } => {
            let mut p = b.init_turn_page();
            match target {
                SurfacePageTarget::Next => p.set_next(()),
                SurfacePageTarget::Prev => p.set_prev(()),
                SurfacePageTarget::Page { page } => p.set_page(*page),
            }
        }
        SurfaceCommand::SetPinned { pinned } => b.set_set_pinned(*pinned),
        SurfaceCommand::ShowCue { text, duration_secs } => {
            let mut cue = b.init_show_cue();
            cue.set_text(text);
            cue.set_duration_secs(*duration_secs);
        }
        SurfaceCommand::SetDisplay(d) => {
            let mut disp = b.init_set_display();
            if let Some(rm) = d.reading_mode {
                disp.set_has_reading_mode(true);
                disp.set_reading_mode(set_surface_reading_mode(rm));
            }
            if let Some(br) = d.brightness {
                disp.set_has_brightness(true);
                disp.set_brightness(set_surface_brightness_mode(br));
            }
            if let Some(scale) = d.staff_scale_pct {
                disp.set_has_staff_scale(true);
                disp.set_staff_scale_pct(scale);
            }
        }
        SurfaceCommand::SetAudioMonitor { enabled } => b.set_set_audio_monitor(*enabled),
        SurfaceCommand::Record(rec) => {
            let r = b.init_record();
            match rec {
                SurfaceRecordCommand::Start { max_secs } => {
                    let mut start = r.init_start();
                    start.set_max_secs(*max_secs);
                }
                SurfaceRecordCommand::Stop { action } => {
                    let mut stop = r.init_stop();
                    stop.set_action(set_record_stop_action(*action));
                }
            }
        }
    }
}

pub fn parse_surface_command(
    reader: surface_capnp::surface_command::Reader<'_>,
) -> Result<SurfaceCommand, DecodeError> {
    use surface_capnp::surface_command::Which;
    match reader.which()? {
        Which::OpenContext(res) => Ok(SurfaceCommand::OpenContext {
            target: res?.to_str()?.to_string(),
        }),
        Which::SelectChart(res) => {
            let c = res?;
            Ok(SurfaceCommand::SelectChart {
                chart_key: c.get_chart_key()?.to_str()?.to_string(),
                force: c.get_force(),
            })
        }
        Which::SelectPart(res) => Ok(SurfaceCommand::SelectPart {
            voice_id: res?.to_str()?.to_string(),
        }),
        Which::TurnPage(res) => {
            use surface_capnp::page_target::Which as PageWhich;
            let target = match res?.which()? {
                PageWhich::Next(()) => SurfacePageTarget::Next,
                PageWhich::Prev(()) => SurfacePageTarget::Prev,
                PageWhich::Page(page) => SurfacePageTarget::Page { page },
            };
            Ok(SurfaceCommand::TurnPage { target })
        }
        Which::SetPinned(pinned) => Ok(SurfaceCommand::SetPinned { pinned }),
        Which::ShowCue(res) => {
            let cue = res?;
            Ok(SurfaceCommand::ShowCue {
                text: cue.get_text()?.to_str()?.to_string(),
                duration_secs: cue.get_duration_secs(),
            })
        }
        Which::SetDisplay(res) => {
            let disp = res?;
            Ok(SurfaceCommand::SetDisplay(SurfaceDisplayUpdate {
                reading_mode: if disp.get_has_reading_mode() {
                    Some(parse_surface_reading_mode(disp.get_reading_mode()?))
                } else {
                    None
                },
                brightness: if disp.get_has_brightness() {
                    Some(parse_surface_brightness_mode(disp.get_brightness()?))
                } else {
                    None
                },
                staff_scale_pct: if disp.get_has_staff_scale() {
                    Some(disp.get_staff_scale_pct())
                } else {
                    None
                },
            }))
        }
        Which::SetAudioMonitor(enabled) => Ok(SurfaceCommand::SetAudioMonitor { enabled }),
        Which::Record(res) => {
            use surface_capnp::record_cmd::Which as RecWhich;
            let rec = match res?.which()? {
                RecWhich::Start(s) => SurfaceRecordCommand::Start {
                    max_secs: s.get_max_secs(),
                },
                RecWhich::Stop(s) => SurfaceRecordCommand::Stop {
                    action: parse_record_stop_action(s.get_action()?),
                },
            };
            Ok(SurfaceCommand::Record(rec))
        }
    }
}

pub fn set_surface_command_reply(
    mut b: surface_capnp::surface_command_outcome::Builder<'_>,
    reply: &SurfaceCommandReply,
) {
    let kind = match &reply.outcome {
        SurfaceCommandOutcome::Applied { .. } => surface_capnp::SurfaceCommandOutcomeKind::Applied,
        SurfaceCommandOutcome::NotInStandMode => {
            surface_capnp::SurfaceCommandOutcomeKind::NotInStandMode
        }
        SurfaceCommandOutcome::HeldLocal { .. } => {
            surface_capnp::SurfaceCommandOutcomeKind::HeldLocal
        }
        SurfaceCommandOutcome::MicNotArmed => surface_capnp::SurfaceCommandOutcomeKind::MicNotArmed,
        SurfaceCommandOutcome::GatedLocal => surface_capnp::SurfaceCommandOutcomeKind::GatedLocal,
        SurfaceCommandOutcome::Rejected { .. } => {
            surface_capnp::SurfaceCommandOutcomeKind::Rejected
        }
        SurfaceCommandOutcome::OutcomeUnknown => {
            surface_capnp::SurfaceCommandOutcomeKind::OutcomeUnknown
        }
    };
    b.set_kind(kind);
    b.set_detail(reply.outcome.detail().unwrap_or(""));
    if let Some(state) = &reply.state {
        set_surface_state(b.init_state(), state);
    }
}

pub fn parse_surface_command_reply(
    reader: surface_capnp::surface_command_outcome::Reader<'_>,
) -> Result<SurfaceCommandReply, DecodeError> {
    let detail = non_empty(reader.get_detail()?.to_str()?);
    let outcome = match reader.get_kind()? {
        surface_capnp::SurfaceCommandOutcomeKind::Applied => {
            SurfaceCommandOutcome::Applied { detail }
        }
        surface_capnp::SurfaceCommandOutcomeKind::NotInStandMode => {
            SurfaceCommandOutcome::NotInStandMode
        }
        surface_capnp::SurfaceCommandOutcomeKind::HeldLocal => {
            SurfaceCommandOutcome::HeldLocal { detail }
        }
        surface_capnp::SurfaceCommandOutcomeKind::MicNotArmed => SurfaceCommandOutcome::MicNotArmed,
        surface_capnp::SurfaceCommandOutcomeKind::GatedLocal => SurfaceCommandOutcome::GatedLocal,
        surface_capnp::SurfaceCommandOutcomeKind::Rejected => SurfaceCommandOutcome::Rejected {
            detail: detail.unwrap_or_default(),
        },
        surface_capnp::SurfaceCommandOutcomeKind::OutcomeUnknown => {
            SurfaceCommandOutcome::OutcomeUnknown
        }
    };
    let state = if reader.has_state() {
        Some(parse_surface_state(reader.get_state()?)?)
    } else {
        None
    };
    Ok(SurfaceCommandReply { outcome, state })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_command_round_trips_every_variant() {
        let samples = vec![
            SurfaceCommand::OpenContext {
                target: "jam-ost".into(),
            },
            SurfaceCommand::SelectChart {
                chart_key: "latest".into(),
                force: true,
            },
            SurfaceCommand::SelectPart {
                voice_id: "V:2".into(),
            },
            SurfaceCommand::TurnPage {
                target: SurfacePageTarget::Next,
            },
            SurfaceCommand::TurnPage {
                target: SurfacePageTarget::Prev,
            },
            SurfaceCommand::TurnPage {
                target: SurfacePageTarget::Page { page: 3 },
            },
            SurfaceCommand::SetPinned { pinned: true },
            SurfaceCommand::ShowCue {
                text: "Repeat from B".into(),
                duration_secs: 8,
            },
            SurfaceCommand::SetDisplay(SurfaceDisplayUpdate {
                reading_mode: Some(SurfaceReadingMode::Color),
                brightness: Some(SurfaceBrightnessMode::Bright),
                staff_scale_pct: Some(115),
            }),
            SurfaceCommand::SetAudioMonitor { enabled: true },
            SurfaceCommand::Record(SurfaceRecordCommand::Start { max_secs: 30 }),
            SurfaceCommand::Record(SurfaceRecordCommand::Stop {
                action: SurfaceRecordStopAction::Send,
            }),
        ];

        for expected in samples {
            let mut msg = capnp::message::Builder::new_default();
            set_surface_command(msg.init_root(), &expected);
            let parsed = parse_surface_command(msg.get_root_as_reader().unwrap()).unwrap();
            assert_eq!(parsed, expected);
        }
    }

    #[test]
    fn surface_reply_and_hello_round_trip() {
        let hello = SurfaceHello {
            instance: "HA2N5V0B".into(),
            kind: SurfaceKind::Stand,
            label: "Lenovo Idea Tab Pro Gen 2".into(),
            initial_aliases: vec!["trombone 1".into(), "Keegan".into(), "stand 4".into()],
            initial_state: SurfaceState {
                mode: SurfaceMode::StandMusic,
                context_id: Some("ctx-1".into()),
                context_label: Some("jam-ost".into()),
                active_chart_key: Some("b1:0".into()),
                active_chart_title: Some("Autumn Leaves".into()),
                active_part: Some("V:2".into()),
                current_page: 2,
                total_pages: 4,
                pinned: true,
                staff_scale_pct: 110,
                reading_mode: SurfaceReadingMode::Color,
                brightness_mode: SurfaceBrightnessMode::Bright,
                audio_monitor_enabled: true,
                remote_mic_armed: true,
                recording: false,
                battery_pct: 84,
                charging: false,
                display_hz: 30,
            },
        };
        let mut msg = capnp::message::Builder::new_default();
        set_surface_hello(msg.init_root(), &hello);
        let parsed_hello = parse_surface_hello(msg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(parsed_hello, hello);

        let reply = SurfaceCommandReply {
            outcome: SurfaceCommandOutcome::HeldLocal {
                detail: Some("chart is pinned".into()),
            },
            state: Some(hello.initial_state.clone()),
        };
        let mut rmsg = capnp::message::Builder::new_default();
        set_surface_command_reply(rmsg.init_root(), &reply);
        let parsed_reply = parse_surface_command_reply(rmsg.get_root_as_reader().unwrap()).unwrap();
        assert_eq!(parsed_reply, reply);
    }
}
