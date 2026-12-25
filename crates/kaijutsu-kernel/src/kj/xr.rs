//! `kj xr` subcommand — typed, gateable control surface for `kaijutsu-xr`.
//!
//! Emits canonical `xr-cmd/1` JSON envelopes as durable blocks in the caller's
//! context (or `--xr-context <label-or-id>`) so agents never hand-roll raw JSON
//! and `kaijutsu.capnp` stays free of VR-specific RPC methods. Policy and nuance
//! live in `gate.toml`, `authority.toml`, and the character's system prompt.

use clap::{Parser, Subcommand, ValueEnum};
use kaijutsu_types::{BlockKind, ContentType, Role, Status};
use serde_json::{Value, json};

use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};

/// Supported `xr-cmd` wire version tag (kept in sync with `kaijutsu-xr::xr_cmd`).
pub const XR_CMD_VERSION: u32 = 1;

#[derive(Parser, Debug)]
#[command(
    name = "xr",
    about = "Send typed xr-cmd/1 cues to a connected kaijutsu-xr headset session.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct XrArgs {
    /// Target context label or id to receive the xr-cmd/1 block (defaults to `.`).
    #[arg(long, global = true)]
    xr_context: Option<String>,
    #[command(subcommand)]
    cmd: XrSubcmd,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum StepDirArg {
    Prev,
    Next,
}

impl StepDirArg {
    fn as_str(self) -> &'static str {
        match self {
            StepDirArg::Prev => "prev",
            StepDirArg::Next => "next",
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub(crate) enum ReactToneArg {
    Good,
    Neutral,
    Bad,
}

impl ReactToneArg {
    fn as_str(self) -> &'static str {
        match self {
            ReactToneArg::Good => "good",
            ReactToneArg::Neutral => "neutral",
            ReactToneArg::Bad => "bad",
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
    /// Toggle push-to-talk microphone state.
    Mic,
    /// Request clean shutdown of the headset session.
    Quit,
}

impl XrSubcmd {
    fn to_payload(&self) -> Result<Value, String> {
        match self {
            XrSubcmd::Whisper { target, text } => {
                let target = target.trim();
                let joined = text.join(" ").trim().to_string();
                if target.is_empty() || joined.is_empty() {
                    return Err("whisper requires non-empty --target and text".into());
                }
                Ok(json!({ "cmd": "whisper", "target": target, "text": joined }))
            }
            XrSubcmd::Choices {
                target,
                prompt,
                options,
            } => {
                let target = target.trim();
                let prompt = prompt.trim();
                let clean: Vec<&str> = options
                    .iter()
                    .map(|o| o.trim())
                    .filter(|o| !o.is_empty())
                    .collect();
                if target.is_empty() || clean.is_empty() {
                    return Err("choices requires non-empty --target and at least one --option".into());
                }
                Ok(json!({
                    "cmd": "choices",
                    "target": target,
                    "prompt": prompt,
                    "options": clean,
                }))
            }
            XrSubcmd::Calm => Ok(json!({ "cmd": "calm" })),
            XrSubcmd::Resume => Ok(json!({ "cmd": "resume" })),
            XrSubcmd::ToggleCalm => Ok(json!({ "cmd": "toggle_calm" })),
            XrSubcmd::Rec { seconds } => {
                if let Some(s) = seconds {
                    Ok(json!({ "cmd": "rec", "seconds": s }))
                } else {
                    Ok(json!({ "cmd": "rec" }))
                }
            }
            XrSubcmd::Dist { step } => Ok(json!({ "cmd": "dist", "step": step })),
            XrSubcmd::Bpm { bpm } => Ok(json!({ "cmd": "bpm", "value": bpm })),
            XrSubcmd::Bar { dir } => Ok(json!({ "cmd": "bar", "dir": dir.as_str() })),
            XrSubcmd::Part { dir } => Ok(json!({ "cmd": "part", "dir": dir.as_str() })),
            XrSubcmd::Recenter { gaze } => {
                let mode = if *gaze { "gaze" } else { "yaw" };
                Ok(json!({ "cmd": "recenter", "mode": mode }))
            }
            XrSubcmd::React { kind } => Ok(json!({ "cmd": "react", "kind": kind.as_str() })),
            XrSubcmd::Mic => Ok(json!({ "cmd": "mic" })),
            XrSubcmd::Quit => Ok(json!({ "cmd": "quit" })),
        }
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

        let mut env = match parsed.cmd.to_payload() {
            Ok(v) => v,
            Err(e) => return KjResult::Err(format!("kj xr: {e}")),
        };

        let target_ctx = {
            let db = self.kernel_db().lock();
            match refs::resolve_context_arg(parsed.xr_context.as_deref(), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj xr: {e}")),
            }
        };

        let cue_id = format!("xr-{}", kaijutsu_types::now_millis());
        if let Some(obj) = env.as_object_mut() {
            obj.insert("v".into(), json!(XR_CMD_VERSION));
            obj.insert("id".into(), json!(cue_id));
        }
        let body = match serde_json::to_string(&env) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj xr: failed to encode envelope: {e}")),
        };

        let block_id = match self.block_store().insert_block(
            target_ctx,
            None,
            None,
            Role::System,
            BlockKind::Text,
            &body,
            Status::Done,
            ContentType::Plain,
        ) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj xr: failed to emit cue block: {e}")),
        };

        KjResult::Ok {
            message: format!("queued xr-cmd/1 ({cue_id}) in '{}'", target_ctx.short()),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(json!({
                "context_id": target_ctx.to_hex(),
                "block_id": block_id.to_key(),
                "envelope": env,
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{BlockFilter, PrincipalId};

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn xr_whisper_and_choices_emit_canonical_envelope() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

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

        let blocks = d.block_store().query_blocks(ctx, &BlockFilter::default()).unwrap();
        assert_eq!(blocks.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&blocks[0].content).unwrap();
        assert_eq!(first["v"], 1);
        assert_eq!(first["cmd"], "whisper");
        assert_eq!(first["target"], "astra");
        assert_eq!(first["text"], "bar 12 ready");

        let second: serde_json::Value = serde_json::from_str(&blocks[1].content).unwrap();
        assert_eq!(second["cmd"], "choices");
        assert_eq!(second["options"], serde_json::json!(["Build", "Drop"]));
    }

    #[tokio::test]
    async fn xr_validates_dist_and_bpm_bounds() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("astra"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, ctx);

        assert!(!d.dispatch(&[s("xr"), s("dist"), s("0")], &c).await.is_ok());
        assert!(!d.dispatch(&[s("xr"), s("bpm"), s("10")], &c).await.is_ok());
        assert!(d.dispatch(&[s("xr"), s("dist"), s("7")], &c).await.is_ok());
        assert!(d.dispatch(&[s("xr"), s("calm")], &c).await.is_ok());
        assert!(d.dispatch(&[s("xr"), s("resume")], &c).await.is_ok());
    }
}
