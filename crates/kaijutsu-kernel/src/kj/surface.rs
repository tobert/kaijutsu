//! `kj surface` subcommand — typed control & telemetry for interactive surfaces
//! (`kaijutsu-surface`, `surface.capnp`), such as music-stand tablets and displays.
//!
//! Safety boundaries enforced locally on each surface:
//! - Remote commands apply ONLY while the surface is in Stand Mode; leaving Stand
//!   Mode is the immediate local off-switch (`not_in_stand_mode`).
//! - Pinned charts are never silently yanked by `chart` without `--force`
//!   (`held_local`).
//! - `record` requires BOTH Stand Mode AND the local "Allow remote mic" toggle
//!   (`mic_not_armed`).

use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use kaijutsu_types::{
    ContentType, SurfaceBrightnessMode, SurfaceCommand, SurfaceCommandOutcome,
    SurfaceCommandReply, SurfaceDisplayUpdate, SurfacePageTarget, SurfaceReadingMode,
    SurfaceRecordCommand, SurfaceRecordStopAction, SurfaceState,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::surface_registry::{SurfaceCommandRequest, SurfaceSessionInfo};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

/// Maximum time `kj surface` waits for one surface round-trip.
const SURFACE_DISPATCH_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Parser, Debug)]
#[command(
    name = "surface",
    about = "Inspect and drive connected kaijutsu-surface tablets/displays (stands, parts, cues, battery, opt-in recording).",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct SurfaceArgs {
    #[command(subcommand)]
    cmd: SurfaceSubcmd,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum PaperModeArg {
    Off,
    Color,
    Bw,
}

impl From<PaperModeArg> for SurfaceReadingMode {
    fn from(v: PaperModeArg) -> Self {
        match v {
            PaperModeArg::Off => Self::Off,
            PaperModeArg::Color => Self::Color,
            PaperModeArg::Bw => Self::BlackWhite,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum BrightnessArg {
    Auto,
    Dim,
    Medium,
    Bright,
    Max,
}

impl From<BrightnessArg> for SurfaceBrightnessMode {
    fn from(v: BrightnessArg) -> Self {
        match v {
            BrightnessArg::Auto => Self::Auto,
            BrightnessArg::Dim => Self::Dim,
            BrightnessArg::Medium => Self::Medium,
            BrightnessArg::Bright => Self::Bright,
            BrightnessArg::Max => Self::Max,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum ToggleArg {
    On,
    Off,
}

impl From<ToggleArg> for bool {
    fn from(v: ToggleArg) -> Self {
        matches!(v, ToggleArg::On)
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum SurfaceSubcmd {
    /// List connected authorized surfaces with aliases, mode, chart/part, and battery.
    List,
    /// Live-inspect one surface by instance, alias, or key nickname.
    Show {
        /// Surface instance, alias (e.g. "Keegan", "trombone 1"), or key nickname.
        target: String,
    },
    /// Manage temporary aliases on a surface (multiple aliases allowed per surface).
    Alias {
        /// Surface instance, existing alias, or key nickname.
        target: String,
        #[command(subcommand)]
        op: AliasOp,
    },
    /// Switch surface(s) to a context (stays in Stand Mode). Pass `all` to target every connected surface.
    Context {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// Context label or UUID.
        context: String,
    },
    /// Cue a chart on surface(s) ("latest" or chart key). Respects local Pin unless --force.
    Chart {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// Chart key or "latest".
        chart: String,
        /// Override local Pin lock.
        #[arg(long)]
        force: bool,
    },
    /// Select an instrument voice/part on surface(s) ("full" for Full Score, or voice ID like "V:2").
    Part {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// Voice ID (e.g. "V:2") or "full".
        part: String,
    },
    /// Turn pages on surface(s): "next", "prev", or a 1-based page number.
    Page {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// "next", "prev", or 1-based page number.
        page: String,
    },
    /// Pin or unpin the active chart on surface(s).
    Pin {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Flash a temporary conductor cue banner on surface(s) without leaving the score.
    Cue {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// Banner text to display.
        text: String,
        /// Display duration in seconds (0 = device default, max 120).
        #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u16).range(0..=120))]
        secs: u16,
    },
    /// Adjust display settings (Lenovo Reading Mode, brightness, staff scale).
    Display {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        /// Reading / paper mode (off, color, bw).
        #[arg(long, value_enum)]
        paper: Option<PaperModeArg>,
        /// Stand brightness preset (auto, dim, medium, bright, max).
        #[arg(long, value_enum)]
        brightness: Option<BrightnessArg>,
        /// Staff engraving scale percentage (75..=150).
        #[arg(long, value_parser = clap::value_parser!(u16).range(75..=150))]
        scale: Option<u16>,
    },
    /// Arm or mute local RenderCue audio playback on surface(s).
    Monitor {
        /// Surface target (instance, alias, key nickname, or `all`).
        target: String,
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Start or stop CAS audio clip capture on a surface (requires Stand Mode + local remote-mic opt-in).
    Record {
        /// Surface instance, alias, or key nickname.
        target: String,
        #[command(subcommand)]
        op: RecordOp,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AliasOp {
    /// Add one or more temporary aliases (e.g. `add 'trombone 1' 'Keegan' 'stand 4'`).
    Add {
        #[arg(required = true)]
        aliases: Vec<String>,
    },
    /// Remove one temporary alias.
    Rm { alias: String },
    /// Clear all temporary aliases on this surface.
    Clear,
}

#[derive(Subcommand, Debug)]
pub(crate) enum RecordOp {
    /// Start capturing a WAV clip into RAM on the surface.
    Start {
        /// Maximum capture duration in seconds (default 60).
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(1..=60))]
        max_secs: u16,
    },
    /// Stop capturing and save/send/discard the WAV clip.
    Stop {
        /// Upload to CAS and attach to the active context (triggers a turn).
        #[arg(long, conflicts_with_all = ["save", "discard"])]
        send: bool,
        /// Upload to CAS only without triggering a turn (default).
        #[arg(long, conflicts_with_all = ["send", "discard"])]
        save: bool,
        /// Discard captured audio without uploading.
        #[arg(long, conflicts_with_all = ["save", "send"])]
        discard: bool,
    },
}

impl Classify for SurfaceArgs {
    fn effect(&self) -> Effect {
        match self.cmd {
            SurfaceSubcmd::List | SurfaceSubcmd::Show { .. } => Effect::Read,
            _ => Effect::Write,
        }
    }
}

fn format_battery(state: &SurfaceState) -> String {
    if state.battery_pct < 0 {
        "batt:?".into()
    } else if state.charging {
        format!("{}%+", state.battery_pct)
    } else {
        format!("{}%", state.battery_pct)
    }
}

fn format_surface_line(info: &SurfaceSessionInfo) -> String {
    let aliases = if info.aliases.is_empty() {
        String::new()
    } else {
        format!(" [{}]", info.aliases.join(", "))
    };
    let nick = info
        .key_comment
        .as_deref()
        .map(|c| format!(" ({c})"))
        .unwrap_or_default();
    let s = &info.state;
    let ctx = s.context_label.as_deref().unwrap_or("-");
    let part = s.active_part.as_deref().unwrap_or("Full");
    let page = if s.total_pages > 0 {
        format!("p{}/{}", s.current_page, s.total_pages)
    } else {
        "p-".into()
    };
    let pin = if s.pinned { " pinned" } else { "" };
    let mic = if s.recording {
        "mic:REC"
    } else if s.remote_mic_armed {
        "mic:armed"
    } else {
        "mic:off"
    };
    format!(
        "{}{}{} · {} · {} · {} {} · paper:{} {}Hz · {} · {}{}",
        info.instance,
        nick,
        aliases,
        s.mode.as_str(),
        ctx,
        part,
        page,
        s.reading_mode.as_str(),
        s.display_hz,
        format_battery(s),
        mic,
        pin,
    )
}

fn surface_info_json(info: &SurfaceSessionInfo) -> Value {
    json!({
        "attach_id": info.attach_id,
        "instance": info.instance,
        "kind": info.kind.as_str(),
        "label": info.label,
        "key_comment": info.key_comment,
        "fingerprint": info.fingerprint,
        "aliases": info.aliases,
        "state": info.state,
    })
}

fn is_all_target(target: &str) -> bool {
    let t = target.trim();
    t.eq_ignore_ascii_case("all") || t == "*"
}

impl KjDispatcher {
    fn surface_auth_scope(&self, caller: &KjCaller) -> (Option<kaijutsu_types::PrincipalId>, bool) {
        let source_ctx = caller.inv.context_id;
        let source_owner = source_ctx.and_then(|ctx| {
            self.kernel_db()
                .lock()
                .live_lineage_root(ctx)
                .ok()
                .flatten()
        });
        let source_is_public = source_ctx.is_some_and(|ctx| {
            self.kernel()
                .may_read_context(ctx, &crate::runtime::console_assist::ReadAs::Other)
                .is_ok()
        });
        (source_owner, source_is_public)
    }

    pub(crate) async fn dispatch_surface(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() || matches!(argv.first().map(|s| s.as_str()), Some("-h" | "--help" | "help")) {
            let mut cmd = <SurfaceArgs as clap::CommandFactory>::command();
            return KjResult::ok_ephemeral(cmd.render_help().to_string(), ContentType::Plain);
        }

        let args = match SurfaceArgs::try_parse_from(argv) {
            Ok(a) => a,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(e.to_string());
            }
        };

        let (source_owner, source_is_public) = self.surface_auth_scope(caller);

        match args.cmd {
            SurfaceSubcmd::List => {
                let surfaces = self.kernel().surface_registry().read().list_authorized(
                    caller.inv.context_id,
                    caller.inv.principal_id,
                    source_owner,
                    source_is_public,
                );
                let msg = if surfaces.is_empty() {
                    "No surfaces connected on kaijutsu-surface.".to_string()
                } else {
                    surfaces
                        .iter()
                        .map(format_surface_line)
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let data = json!({
                    "surfaces": surfaces.iter().map(surface_info_json).collect::<Vec<_>>(),
                });
                KjResult::ok_with_data(msg, data)
            }
            SurfaceSubcmd::Show { target } => {
                let (info, sender) = match self.kernel().surface_registry().read().resolve_one(
                    &target,
                    caller.inv.context_id,
                    caller.inv.principal_id,
                    source_owner,
                    source_is_public,
                ) {
                    Ok(pair) => pair,
                    Err(e) => return KjResult::Err(format!("kj surface show: {e}")),
                };

                let (reply_tx, reply_rx) = oneshot::channel();
                if sender
                    .send(SurfaceCommandRequest::Inspect { reply: reply_tx })
                    .await
                    .is_err()
                {
                    return KjResult::Err(format!(
                        "kj surface show: '{}' disconnected before inspect",
                        info.instance
                    ));
                }
                let live_state = match tokio::time::timeout(SURFACE_DISPATCH_TIMEOUT, reply_rx).await {
                    Ok(Ok(Ok(state))) => {
                        self.kernel()
                            .surface_registry()
                            .write()
                            .update_state(info.attach_id, state.clone());
                        state
                    }
                    Ok(Ok(Err(e))) => {
                        return KjResult::Err(format!("kj surface show: inspect failed: {e}"));
                    }
                    Ok(Err(_)) | Err(_) => {
                        return KjResult::Err(format!(
                            "kj surface show: '{}' timed out inspecting state",
                            info.instance
                        ));
                    }
                };
                let mut fresh = info;
                fresh.state = live_state;
                KjResult::ok_with_data(format_surface_line(&fresh), surface_info_json(&fresh))
            }
            SurfaceSubcmd::Alias { target, op } => {
                let (info, _) = match self.kernel().surface_registry().read().resolve_one(
                    &target,
                    caller.inv.context_id,
                    caller.inv.principal_id,
                    source_owner,
                    source_is_public,
                ) {
                    Ok(pair) => pair,
                    Err(e) => return KjResult::Err(format!("kj surface alias: {e}")),
                };

                let mut reg = self.kernel().surface_registry().write();
                let updated = match op {
                    AliasOp::Add { aliases } => reg.add_aliases(info.attach_id, &aliases),
                    AliasOp::Rm { alias } => reg.remove_alias(info.attach_id, &alias).map(|(_, a)| a),
                    AliasOp::Clear => {
                        reg.clear_aliases(info.attach_id);
                        Some(Vec::new())
                    }
                };
                let aliases = updated.unwrap_or_default();
                let summary = if aliases.is_empty() {
                    format!("surface {}: aliases cleared", info.instance)
                } else {
                    format!("surface {}: aliases = [{}]", info.instance, aliases.join(", "))
                };
                KjResult::ok_with_data(
                    summary,
                    json!({
                        "instance": info.instance,
                        "aliases": aliases,
                    }),
                )
            }
            SurfaceSubcmd::Context { target, context } => {
                self.send_surface_command(
                    &target,
                    SurfaceCommand::OpenContext { target: context },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Chart {
                target,
                chart,
                force,
            } => {
                self.send_surface_command(
                    &target,
                    SurfaceCommand::SelectChart {
                        chart_key: chart,
                        force,
                    },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Part { target, part } => {
                let voice_id = if part.eq_ignore_ascii_case("full") {
                    String::new()
                } else {
                    part
                };
                self.send_surface_command(
                    &target,
                    SurfaceCommand::SelectPart { voice_id },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Page { target, page } => {
                let page_target = if page.eq_ignore_ascii_case("next") {
                    SurfacePageTarget::Next
                } else if page.eq_ignore_ascii_case("prev") {
                    SurfacePageTarget::Prev
                } else {
                    match page.parse::<u32>() {
                        Ok(n) if n >= 1 => SurfacePageTarget::Page { page: n },
                        _ => {
                            return KjResult::Err(format!(
                                "kj surface page: expected 'next', 'prev', or a 1-based page number, got '{page}'"
                            ));
                        }
                    }
                };
                self.send_surface_command(
                    &target,
                    SurfaceCommand::TurnPage { target: page_target },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Pin { target, state } => {
                self.send_surface_command(
                    &target,
                    SurfaceCommand::SetPinned {
                        pinned: state.into(),
                    },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Cue { target, text, secs } => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return KjResult::Err("kj surface cue: text cannot be empty".into());
                }
                self.send_surface_command(
                    &target,
                    SurfaceCommand::ShowCue {
                        text: trimmed.to_string(),
                        duration_secs: secs,
                    },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Display {
                target,
                paper,
                brightness,
                scale,
            } => {
                if paper.is_none() && brightness.is_none() && scale.is_none() {
                    return KjResult::Err(
                        "kj surface display: pass at least one of --paper, --brightness, or --scale".into(),
                    );
                }
                self.send_surface_command(
                    &target,
                    SurfaceCommand::SetDisplay(SurfaceDisplayUpdate {
                        reading_mode: paper.map(Into::into),
                        brightness: brightness.map(Into::into),
                        staff_scale_pct: scale,
                    }),
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Monitor { target, state } => {
                self.send_surface_command(
                    &target,
                    SurfaceCommand::SetAudioMonitor {
                        enabled: state.into(),
                    },
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
            SurfaceSubcmd::Record { target, op } => {
                if is_all_target(&target) {
                    return KjResult::Err(
                        "kj surface record: must target one specific surface, not `all`".into(),
                    );
                }
                let rec = match op {
                    RecordOp::Start { max_secs } => SurfaceRecordCommand::Start { max_secs },
                    RecordOp::Stop {
                        send,
                        save: _,
                        discard,
                    } => {
                        let action = if discard {
                            SurfaceRecordStopAction::Discard
                        } else if send {
                            SurfaceRecordStopAction::Send
                        } else {
                            SurfaceRecordStopAction::Save
                        };
                        SurfaceRecordCommand::Stop { action }
                    }
                };
                self.send_surface_command(
                    &target,
                    SurfaceCommand::Record(rec),
                    caller,
                    source_owner,
                    source_is_public,
                )
                .await
            }
        }
    }

    async fn send_surface_command(
        &self,
        target: &str,
        command: SurfaceCommand,
        caller: &KjCaller,
        source_owner: Option<kaijutsu_types::PrincipalId>,
        source_is_public: bool,
    ) -> KjResult {
        let targets = if is_all_target(target) {
            let list = self.kernel().surface_registry().read().all_authorized_senders(
                caller.inv.context_id,
                caller.inv.principal_id,
                source_owner,
                source_is_public,
            );
            if list.is_empty() {
                return KjResult::Err(
                    "kj surface: no authorized surfaces are attached on kaijutsu-surface".into(),
                );
            }
            list
        } else {
            match self.kernel().surface_registry().read().resolve_one(
                target,
                caller.inv.context_id,
                caller.inv.principal_id,
                source_owner,
                source_is_public,
            ) {
                Ok(pair) => vec![pair],
                Err(e) => return KjResult::Err(format!("kj surface: {e}")),
            }
        };

        let futures_iter = targets.into_iter().map(|(info, sender)| {
            let cmd = command.clone();
            let source_context = caller.inv.context_id;
            let caller_principal = caller.inv.principal_id;
            let kernel = self.kernel().clone();
            async move {
                let cue_id = uuid::Uuid::new_v4().to_string();
                let (reply_tx, reply_rx) = oneshot::channel();
                let reply = match tokio::time::timeout(SURFACE_DISPATCH_TIMEOUT, async {
                    if sender
                        .send(SurfaceCommandRequest::Apply {
                            cue_id: cue_id.clone(),
                            command: cmd.clone(),
                            source_context,
                            caller_principal,
                            reply: reply_tx,
                        })
                        .await
                        .is_err()
                    {
                        return SurfaceCommandReply {
                            outcome: SurfaceCommandOutcome::Rejected {
                                detail: "surface disconnected".into(),
                            },
                            state: None,
                        };
                    }
                    match reply_rx.await {
                        Ok(r) => r,
                        Err(_) => SurfaceCommandReply {
                            outcome: SurfaceCommandOutcome::OutcomeUnknown,
                            state: None,
                        },
                    }
                })
                .await
                {
                    Ok(r) => {
                        if let Some(ref st) = r.state {
                            kernel
                                .surface_registry()
                                .write()
                                .update_state(info.attach_id, st.clone());
                        }
                        r
                    }
                    Err(_) => SurfaceCommandReply {
                        outcome: SurfaceCommandOutcome::OutcomeUnknown,
                        state: None,
                    },
                };

                let detail_suffix = reply
                    .outcome
                    .detail()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                let line = format!(
                    "{}: {} -> {}{}",
                    info.instance,
                    cmd.name(),
                    reply.outcome.as_str(),
                    detail_suffix
                );
                let row = json!({
                    "instance": info.instance,
                    "cue_id": cue_id,
                    "command": cmd.name(),
                    "outcome": reply.outcome,
                    "state": reply.state,
                });
                (line, row)
            }
        });

        let pairs = futures::future::join_all(futures_iter).await;
        let (lines, results_json): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();

        KjResult::ok_with_data(
            lines.join("\n"),
            json!({
                "transport": kaijutsu_types::SSH_SURFACE_SUBSYSTEM,
                "results": results_json,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{performer_caller, register_context, test_dispatcher};
    use kaijutsu_types::{PrincipalId, SessionId, SurfaceHello, SurfaceKind, SurfaceMode};
    use tokio::sync::mpsc;

    fn s(v: &str) -> String {
        v.to_string()
    }

    fn mock_hello(instance: &str, mode: SurfaceMode, pinned: bool, mic_armed: bool) -> SurfaceHello {
        SurfaceHello {
            instance: instance.into(),
            kind: SurfaceKind::Stand,
            label: "Lenovo TB373FU".into(),
            initial_aliases: vec!["trombone 1".into(), "Keegan".into(), "stand 4".into()],
            initial_state: SurfaceState {
                mode,
                pinned,
                remote_mic_armed: mic_armed,
                battery_pct: 87,
                ..SurfaceState::default()
            },
        }
    }

    #[tokio::test]
    async fn surface_list_alias_and_local_gates_round_trip() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("jam-ost"), None, principal);
        let c = performer_caller(&d, ctx);

        let (tx, mut rx) = mpsc::channel::<SurfaceCommandRequest>(8);
        let attached = d.kernel().surface_registry().write().attach(
            SessionId::new(),
            c.inv.principal_id,
            Some(c.inv.principal_id),
            Some("lenovo-idea-tab-pro-kaijutsu (stand-4 HA24VKCH)".into()),
            "SHA256:testfp",
            mock_hello("HA24VKCH", SurfaceMode::StandMusic, true, false),
            tx,
        );

        let worker = tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                match req {
                    SurfaceCommandRequest::Inspect { reply } => {
                        let _ = reply.send(Ok(SurfaceState {
                            mode: SurfaceMode::StandMusic,
                            pinned: true,
                            battery_pct: 86,
                            ..SurfaceState::default()
                        }));
                    }
                    SurfaceCommandRequest::Apply { command, reply, .. } => {
                        let outcome = match command {
                            SurfaceCommand::SelectChart { force: false, .. } => {
                                SurfaceCommandOutcome::HeldLocal {
                                    detail: Some("chart is pinned".into()),
                                }
                            }
                            SurfaceCommand::Record(_) => SurfaceCommandOutcome::MicNotArmed,
                            _ => SurfaceCommandOutcome::Applied { detail: None },
                        };
                        let _ = reply.send(SurfaceCommandReply {
                            outcome,
                            state: Some(SurfaceState {
                                mode: SurfaceMode::StandMusic,
                                pinned: true,
                                battery_pct: 86,
                                ..SurfaceState::default()
                            }),
                        });
                    }
                }
            }
        });

        // List sees key comment, aliases, and battery.
        let list_res = d.dispatch(&[s("surface"), s("list")], &c).await;
        assert!(list_res.is_ok(), "{list_res:?}");
        assert!(list_res.message().contains("HA24VKCH"));
        assert!(list_res.message().contains("Keegan"));
        assert!(list_res.message().contains("87%"));

        // Chart on pinned stand returns held_local when --force is absent.
        let chart_res = d
            .dispatch(&[s("surface"), s("chart"), s("Keegan"), s("latest")], &c)
            .await;
        assert!(chart_res.is_ok(), "{chart_res:?}");
        assert!(chart_res.message().contains("held_local"));

        // Chart with --force applies.
        let force_res = d
            .dispatch(
                &[s("surface"), s("chart"), s("trombone 1"), s("latest"), s("--force")],
                &c,
            )
            .await;
        assert!(force_res.is_ok(), "{force_res:?}");
        assert!(force_res.message().contains("applied"));

        // Record when remote_mic_armed == false returns mic_not_armed.
        let rec_res = d
            .dispatch(&[s("surface"), s("record"), s("stand 4"), s("start")], &c)
            .await;
        assert!(rec_res.is_ok(), "{rec_res:?}");
        assert!(rec_res.message().contains("mic_not_armed"));

        // Alias add/rm updates live registry.
        let alias_res = d
            .dispatch(
                &[s("surface"), s("alias"), s("Keegan"), s("add"), s("soloist")],
                &c,
            )
            .await;
        assert!(alias_res.is_ok(), "{alias_res:?}");
        assert!(alias_res.message().contains("soloist"));

        assert!(d.kernel().surface_registry().write().detach(attached.attach_id));
        worker.abort();
    }
}
