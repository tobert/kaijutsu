//! `kj xr` subcommand — typed control surface for `kaijutsu-xr`.
//!
//! Dispatches typed [`XrCommand`] payloads over the kernel's [`XrRegistry`] to
//! a connected headset on the dedicated `kaijutsu-xr` SSH subsystem (`xr.capnp`,
//! `XR_WIRE_VERSION = 2`) without stuffing `xr-cmd/1` JSON into block logs.
//!
//! Headset safety stays enforced locally on the headset:
//! - 2 s `AgentGate` coalesces automated commands (`GatedLocal`).
//! - Local `B` / `Esc` calm hold always overrides remote commands (`HeldLocal`).
//! - No remote microphone-open command exists on `kj xr` or `xr.capnp`.

use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use kaijutsu_types::{
    ContentType, XrCommand, XrCommandOutcome, XrCommandReply, XrReactTone, XrRecenterMode,
    XrStepDir,
};
use serde_json::json;
use tokio::sync::oneshot;

use crate::xr_registry::XrCommandRequest;

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

/// Wire version matching `kaijutsu_types::XR_WIRE_VERSION` (`xr.capnp`).
pub const XR_WIRE_VERSION: u32 = kaijutsu_types::XR_WIRE_VERSION;

/// Maximum time `kj xr` waits for a headset `applyCommand` round-trip.
const XR_DISPATCH_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Parser, Debug)]
#[command(
    name = "xr",
    about = "Send typed xr.capnp scene commands to a connected kaijutsu-xr headset session.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct XrArgs {
    #[command(subcommand)]
    cmd: XrSubcmd,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum StepDirArg {
    Prev,
    Next,
}

impl From<StepDirArg> for XrStepDir {
    fn from(dir: StepDirArg) -> Self {
        match dir {
            StepDirArg::Prev => Self::Prev,
            StepDirArg::Next => Self::Next,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum ReactToneArg {
    Good,
    Neutral,
    Bad,
}

impl From<ReactToneArg> for XrReactTone {
    fn from(tone: ReactToneArg) -> Self {
        match tone {
            ReactToneArg::Good => Self::Good,
            ReactToneArg::Neutral => Self::Neutral,
            ReactToneArg::Bad => Self::Bad,
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum XrSubcmd {
    /// Show a short thought-bubble whisper above a buddy.
    Whisper {
        /// Buddy/character label (e.g. astra, banto, supervisor).
        #[arg(long)]
        target: String,
        /// Short whisper text (kept concise; no prose walls).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Show an N-choice prompt card floating out of a buddy's thought bubble.
    Choices {
        /// Buddy/character label.
        #[arg(long)]
        target: String,
        /// Short question prompt.
        #[arg(long)]
        prompt: String,
        /// Choice label (repeat for each option).
        #[arg(long = "option", required = true)]
        options: Vec<String>,
    },
    /// Enter quiet calm mode in the headset.
    Calm,
    /// Leave calm mode so active visual cues and voice flow resume.
    Resume,
    /// Toggle calm mode.
    ToggleCalm,
    /// Start or stop an on-demand 16:9 `.y4m` clip capture.
    Rec {
        /// Optional bounded capture duration in seconds.
        #[arg(long)]
        seconds: Option<u32>,
    },
    /// Set the score stand distance step (1..=9).
    Dist {
        /// Distance step, from 1 to 9.
        #[arg(value_parser = clap::value_parser!(u8).range(1..=9))]
        step: u8,
    },
    /// Set room tempo in BPM (30..=300).
    Bpm {
        /// Beats per minute, from 30 to 300.
        #[arg(value_parser = clap::value_parser!(u16).range(30..=300))]
        bpm: u16,
    },
    /// Step to the previous or next engraved bar.
    Bar {
        /// Which way to step.
        dir: StepDirArg,
    },
    /// Switch to the previous or next score voice/part.
    Part {
        /// Which way to step.
        dir: StepDirArg,
    },
    /// Recenter the headset heading (or yaw+pitch with --gaze).
    Recenter {
        #[arg(long)]
        gaze: bool,
    },
    /// Flash a reaction ring at stand depth.
    React {
        /// Tone of the reaction ring.
        kind: ReactToneArg,
    },
    /// Request clean shutdown of the headset session.
    Quit,
}

impl XrSubcmd {
    fn to_command(&self) -> Result<XrCommand, String> {
        let cmd = match self {
            XrSubcmd::Whisper { target, text } => {
                let target = target.trim().to_string();
                let joined = text.join(" ").trim().to_string();
                XrCommand::Whisper {
                    target,
                    text: joined,
                }
            }
            XrSubcmd::Choices {
                target,
                prompt,
                options,
            } => {
                let target = target.trim().to_string();
                let prompt = prompt.trim().to_string();
                let clean: Vec<String> = options
                    .iter()
                    .map(|o| o.trim())
                    .filter(|o| !o.is_empty())
                    .map(str::to_string)
                    .collect();
                XrCommand::Choices {
                    target,
                    prompt,
                    options: clean,
                }
            }
            XrSubcmd::Calm => XrCommand::Calm,
            XrSubcmd::Resume => XrCommand::Resume,
            XrSubcmd::ToggleCalm => XrCommand::ToggleCalm,
            XrSubcmd::Rec { seconds } => XrCommand::Rec { seconds: *seconds },
            XrSubcmd::Dist { step } => XrCommand::Dist { step: *step },
            XrSubcmd::Bpm { bpm } => XrCommand::Bpm { value: *bpm },
            XrSubcmd::Bar { dir } => XrCommand::Bar { dir: (*dir).into() },
            XrSubcmd::Part { dir } => XrCommand::Part { dir: (*dir).into() },
            XrSubcmd::Recenter { gaze } => XrCommand::Recenter {
                mode: if *gaze {
                    XrRecenterMode::Gaze
                } else {
                    XrRecenterMode::Yaw
                },
            },
            XrSubcmd::React { kind } => XrCommand::React {
                tone: (*kind).into(),
            },
            XrSubcmd::Quit => XrCommand::Quit,
        };
        cmd.validate()?;
        Ok(cmd)
    }
}

impl Classify for XrArgs {
    fn effect(&self) -> Effect {
        Effect::Write
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_xr(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::try_parse_cached::<XrArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj xr: {e}"));
            }
        };

        let command = match parsed.cmd.to_command() {
            Ok(cmd) => cmd,
            Err(e) => return KjResult::Err(format!("kj xr: {e}")),
        };

        let source_ctx = caller.inv.context_id;
        let caller_principal = caller.inv.principal_id;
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

        let Some((session, sender)) = self
            .kernel()
            .xr_registry()
            .read()
            .authorized_sender(source_ctx, caller_principal, source_owner, source_is_public)
        else {
            return KjResult::Err(
                "kj xr: no authorized headset is attached on kaijutsu-xr for this context; connect kaijutsu-xr first"
                    .into(),
            );
        };

        let cue_id = format!("xr-{}", kaijutsu_types::now_millis());
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = XrCommandRequest::Apply {
            cue_id: cue_id.clone(),
            command: command.clone(),
            source_context: source_ctx,
            caller_principal,
            reply: reply_tx,
        };

        let dispatch_res = tokio::time::timeout(XR_DISPATCH_TIMEOUT, async {
            if sender.send(req).await.is_err() {
                return Err(format!(
                    "kj xr: outcome_unknown — headset session '{}' disconnected before accepting command ({cue_id})",
                    session.instance
                ));
            }
            Ok(match reply_rx.await {
                Ok(reply) => reply,
                Err(_) => XrCommandReply::outcome_unknown(
                    "headset session closed before confirming outcome; do not auto-retry",
                ),
            })
        })
        .await;

        let reply = match dispatch_res {
            Ok(Ok(reply)) => reply,
            Ok(Err(msg)) => return KjResult::Err(msg),
            Err(_) => XrCommandReply::outcome_unknown(format!(
                "headset did not confirm within {XR_DISPATCH_TIMEOUT:?}; do not auto-retry"
            )),
        };

        let payload_data = json!({
            "transport": kaijutsu_types::SSH_XR_SUBSYSTEM,
            "wire_version": XR_WIRE_VERSION,
            "cue_id": cue_id,
            "instance": session.instance,
            "outcome": reply.outcome.as_str(),
            "detail": reply.detail,
            "scene": reply.scene,
            "command": command,
        });

        match &reply.outcome {
            XrCommandOutcome::Applied => KjResult::Ok {
                message: format!(
                    "xr applied ({cue_id}) on '{}'{}",
                    session.instance,
                    if reply.detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", reply.detail)
                    }
                ),
                content_type: ContentType::Plain,
                ephemeral: true,
                data: Some(payload_data),
            },
            XrCommandOutcome::HeldLocal => KjResult::Ok {
                message: format!(
                    "xr held_local ({cue_id}) on '{}': {}",
                    session.instance,
                    if reply.detail.is_empty() {
                        "local calm hold kept the scene unchanged"
                    } else {
                        &reply.detail
                    }
                ),
                content_type: ContentType::Plain,
                ephemeral: true,
                data: Some(payload_data),
            },
            XrCommandOutcome::GatedLocal => KjResult::Ok {
                message: format!(
                    "xr gated_local ({cue_id}) on '{}': {}",
                    session.instance,
                    if reply.detail.is_empty() {
                        "local 2 s AgentGate deferred the command"
                    } else {
                        &reply.detail
                    }
                ),
                content_type: ContentType::Plain,
                ephemeral: true,
                data: Some(payload_data),
            },
            XrCommandOutcome::Rejected { reason } => KjResult::Err(format!(
                "kj xr: rejected ({cue_id}) on '{}': {}",
                session.instance,
                if reason.is_empty() { &reply.detail } else { reason }
            )),
            XrCommandOutcome::OutcomeUnknown => KjResult::Err(format!(
                "kj xr: outcome_unknown ({cue_id}) on '{}': {}",
                session.instance,
                if reply.detail.is_empty() {
                    "channel lost before confirmation"
                } else {
                    &reply.detail
                }
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use crate::xr_registry::XrCommandRequest;
    use kaijutsu_types::{
        BlockFilter, PrincipalId, SessionId, XrCommand, XrCommandReply, XrSceneState,
    };
    use tokio::sync::mpsc;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn xr_errors_honestly_when_no_headset_is_attached() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

        let res = d.dispatch(&[s("xr"), s("calm")], &c).await;
        assert!(!res.is_ok(), "must fail when no headset is attached");
        assert!(
            res.message().contains("no authorized headset is attached"),
            "expected honest unattached error, got: {}",
            res.message()
        );
    }

    #[tokio::test]
    async fn xr_does_not_route_to_unrelated_principals_headset() {
        let d = test_dispatcher().await;
        let caller_owner = PrincipalId::new();
        let foreign_principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, caller_owner);
        let foreign_ctx = register_context(&d, Some("foreign"), None, foreign_principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

        let (tx, mut rx) = mpsc::channel::<XrCommandRequest>(4);
        let attached = d.kernel().xr_registry().write().attach(
            SessionId::new(),
            foreign_principal,
            Some(foreign_principal),
            "foreign-headset",
            Some(foreign_ctx),
            tx,
        );
        let res = d.dispatch(&[s("xr"), s("calm")], &c).await;
        assert!(!res.is_ok(), "must refuse routing to an unrelated principal's headset");
        assert!(rx.try_recv().is_err(), "foreign headset must receive nothing");
        assert!(d.kernel().xr_registry().write().detach(attached.attach_id));
    }

    #[tokio::test]
    async fn xr_dispatches_typed_commands_over_registry_and_reports_outcomes_without_block_stuffing() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

        let (tx, mut rx) = mpsc::channel::<XrCommandRequest>(8);
        let attached = d.kernel().xr_registry().write().attach(
            SessionId::new(),
            principal,
            Some(principal),
            "bsb2-test",
            Some(ctx),
            tx,
        );
        let headset_task = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(req) = rx.recv().await {
                if let XrCommandRequest::Apply { command, reply, .. } = req {
                    seen.push(command.clone());
                    let resp = match command {
                        XrCommand::Whisper { .. } => {
                            XrCommandReply::applied(Some(XrSceneState::default()))
                        }
                        XrCommand::Choices { .. } => {
                            XrCommandReply::gated_local("2 s AgentGate active", None)
                        }
                        XrCommand::Calm => XrCommandReply::held_local(
                            "local B/Esc hold active",
                            Some(XrSceneState {
                                calm: true,
                                local_hold_active: true,
                                ..XrSceneState::default()
                            }),
                        ),
                        XrCommand::Dist { .. } => XrCommandReply::rejected("stand locked", None),
                        _ => XrCommandReply::outcome_unknown("dropped"),
                    };
                    let _ = reply.send(resp);
                }
            }
            seen
        });

        let res = d
            .dispatch(
                &[
                    s("xr"),
                    s("whisper"),
                    s("--target"),
                    s("astra"),
                    s("bar"),
                    s("12"),
                    s("ready"),
                ],
                &c,
            )
            .await;
        assert!(res.is_ok(), "whisper failed: {}", res.message());
        assert!(res.message().contains("applied"), "{}", res.message());

        let res = d
            .dispatch(
                &[
                    s("xr"),
                    s("choices"),
                    s("--target"),
                    s("astra"),
                    s("--prompt"),
                    s("Next?"),
                    s("--option"),
                    s("Build"),
                    s("--option"),
                    s("Drop"),
                ],
                &c,
            )
            .await;
        assert!(res.is_ok(), "choices failed: {}", res.message());
        assert!(res.message().contains("gated_local"), "{}", res.message());

        let res = d.dispatch(&[s("xr"), s("calm")], &c).await;
        assert!(res.is_ok(), "calm failed: {}", res.message());
        assert!(res.message().contains("held_local"), "{}", res.message());

        let res = d.dispatch(&[s("xr"), s("dist"), s("7")], &c).await;
        assert!(!res.is_ok(), "rejected command must return Err");
        assert!(res.message().contains("rejected"), "{}", res.message());

        assert!(d.kernel().xr_registry().write().detach(attached.attach_id));
        let seen = headset_task.await.unwrap();
        assert_eq!(seen.len(), 4);

        let blocks = d
            .block_store()
            .query_blocks(ctx, &BlockFilter::default())
            .unwrap();
        assert!(
            blocks.is_empty(),
            "protocol v2 must not stuff xr-cmd/1 JSON envelopes into the block log"
        );
    }

    #[tokio::test]
    async fn xr_rejects_remote_mic_and_out_of_range_bounds() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

        assert!(
            !d.dispatch(&[s("xr"), s("mic")], &c).await.is_ok(),
            "remote mic open must be absent"
        );
        assert!(!d.dispatch(&[s("xr"), s("dist"), s("0")], &c).await.is_ok());
        assert!(!d.dispatch(&[s("xr"), s("bpm"), s("10")], &c).await.is_ok());
    }
}
