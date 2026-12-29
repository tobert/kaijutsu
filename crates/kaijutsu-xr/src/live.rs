//! Read-only live kernel bridge for `kaijutsu-xr` (Step 2).
//!
//! Connects via `kaijutsu-client::spawn_actor_thread` with no `user`-key input
//! authority or `xr-helper` context required:
//! - Lists tracks and contexts periodically so new music/activity appears live.
//! - Picks `--track` (or the first playing track, else the first track), or
//!   falls back to `--context` (or the newest live `astra`/`banto` context)
//!   when no tracks exist.
//! - Calls `actor.watch_contexts([ctx], [])` so the 1024-slot broadcast channel
//!   is never flooded with unrelated streaming tokens.
//! - Filters `BeatSync` strictly to the active target's `ContextId` and
//!   validates timestamps against `actor.clock_handle().now_ns()`.
//! - Pulls the latest `ContentType::Abc` block whenever the watched context changes.

use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp::Side, twoparty};
use futures::AsyncReadExt;
use kaijutsu_audio::{BeatRef, RefDisposition};
use kaijutsu_client::{
    HostKeyPolicy, KeySource, ServerEvent, SshClient, SshConfig, context_feed::FeedEvent,
    rpc::{ContextInfo, TrackInfo}, spawn_actor_thread,
};
use kaijutsu_types::{
    BlockQuery, ContentType, ContextId, SSH_XR_SUBSYSTEM, Status, XR_WIRE_VERSION,
    XrCommand as WireXrCommand,
};
use kaijutsu_wire::{
    parse_xr_command, set_xr_command_reply, set_xr_scene_state,
    xr_capnp::{headset, xr_host},
    xr_reader_options,
};
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::avatar::{BuddyActivity, EnsembleCandidate, PlacedBuddy, build_horizon_roster};
use crate::bubbles::{BubbleCard, abc_title_whisper};
#[cfg(test)]
use crate::xr_cmd::HeadsetCommandGate;

/// Connection options for read-only live attach.
#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub key_source: KeySource,
    pub track: Option<String>,
    pub context: Option<String>,
}

impl LiveConfig {
    pub fn into_ssh_config(self) -> (SshConfig, Option<String>, Option<String>) {
        let cfg = SshConfig {
            host: self.host,
            port: self.port,
            username: self.username,
            key_source: self.key_source,
            host_key_policy: HostKeyPolicy::DefaultKnownHosts,
        };
        (cfg, self.track, self.context)
    }
}

/// Non-blocking messages delivered from the RPC bridge to the render loop.
pub enum LiveEvent {
    Status(String),
    Beat {
        track_id: String,
        beat_ref: BeatRef,
        at: std::time::Instant,
    },
    ScoreAbc {
        track_id: String,
        abc: String,
    },
    Snapshot {
        track_count: usize,
        playing_count: usize,
        context_count: usize,
    },
    Ensemble(Vec<PlacedBuddy>),
    Bubble(BubbleCard),
    /// Typed scene command received over `kaijutsu-xr` (`xr.capnp:Headset.applyCommand`).
    /// The render loop evaluates this against its authoritative [`HeadsetCommandGate`]
    /// (local `B`/`Esc` calm hold + 2 s `AgentGate`), applies accepted mutations,
    /// and confirms the outcome on `reply`.
    Command {
        cue_id: String,
        command: WireXrCommand,
        reply: tokio::sync::oneshot::Sender<kaijutsu_types::XrCommandReply>,
    },
    /// Read-only scene inspection (`xr.capnp:Headset.inspect`) answered from
    /// the render loop's authoritative [`HeadsetCommandGate`].
    Inspect {
        reply: tokio::sync::oneshot::Sender<kaijutsu_types::XrSceneState>,
    },
}

/// Spawn the background Tokio/RPC bridge thread and return a receiver of
/// [`LiveEvent`]s. Dropping the returned receiver shuts the bridge down cleanly.
pub fn spawn(config: LiveConfig) -> std::io::Result<mpsc::Receiver<LiveEvent>> {
    let (tx, rx) = mpsc::channel();
    let (ssh_cfg, wanted_track, wanted_context) = config.into_ssh_config();
    std::thread::Builder::new()
        .name("kaijutsu-xr-live".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(LiveEvent::Status(format!("live runtime error: {e}")));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                run_bridge(ssh_cfg, wanted_track, wanted_context, tx).await;
            }));
        })?;
    Ok(rx)
}

fn pick_track<'a>(tracks: &'a [TrackInfo], wanted: Option<&str>) -> Option<&'a TrackInfo> {
    if let Some(name) = wanted {
        return tracks.iter().find(|t| t.id.eq_ignore_ascii_case(name));
    }
    tracks
        .iter()
        .find(|t| t.playing)
        .or_else(|| tracks.first())
}

fn pick_context<'a>(contexts: &'a [ContextInfo], wanted: Option<&str>) -> Option<&'a ContextInfo> {
    let live = contexts.iter().filter(|c| !c.archived);
    if let Some(name) = wanted {
        let lower = name.trim().to_ascii_lowercase();
        return live.clone()
            .find(|c| {
                c.label.eq_ignore_ascii_case(&lower)
                    || c.id.to_string().to_ascii_lowercase().starts_with(&lower)
            })
            .or_else(|| {
                live.clone()
                    .filter(|c| c.label.to_ascii_lowercase().contains(&lower))
                    .max_by_key(|c| c.last_activity_at.unwrap_or(0))
            });
    }
    // Prefer the most recently active `astra` or `banto` context when no tracks exist.
    live.filter(|c| {
        let l = c.label.to_ascii_lowercase();
        l.contains("astra") || l.contains("banto")
    })
    .max_by_key(|c| c.last_activity_at.unwrap_or(0))
}

fn extract_fenced_abc(text: &str) -> Option<String> {
    let mut rest = text;
    let mut latest = None;
    while let Some(idx) = rest.find("```") {
        let after = &rest[idx + 3..];
        let Some(nl) = after.find('\n') else { break };
        let lang = after[..nl].trim().to_ascii_lowercase();
        let body_start = &after[nl + 1..];
        let Some(end) = body_start.find("```") else { break };
        if lang == "abc" {
            let body = body_start[..end].trim();
            if body.contains("K:") && !body.is_empty() {
                latest = Some(body.to_string());
            }
        }
        rest = &body_start[end + 3..];
    }
    latest
}

async fn fetch_latest_abc(
    actor: &kaijutsu_client::ActorHandle,
    ctx_id: ContextId,
) -> Option<String> {
    let blocks = actor
        .get_blocks_query(ctx_id, BlockQuery::All)
        .await
        .ok()?;
    // Prefer dedicated ContentType::Abc blocks, then fall back to fenced ```abc in text/markdown.
    blocks
        .iter()
        .rev()
        .filter(|b| !b.excluded && !b.content.trim().is_empty())
        .find_map(|b| {
            if b.content_type == ContentType::Abc {
                Some(b.content.clone())
            } else {
                extract_fenced_abc(&b.content)
            }
        })
}

/// Local `xr.capnp:Headset` capability served over `kaijutsu-xr`.
/// Routes `inspect` and `applyCommand` directly to the render loop so the
/// renderer's single authoritative [`HeadsetCommandGate`] (including local
/// `B`/`Esc` calm hold and 2 s `AgentGate`) always decides and confirms the
/// real outcome.
struct LiveHeadsetServer {
    tx: mpsc::Sender<LiveEvent>,
}

const RENDER_LOOP_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

impl headset::Server for LiveHeadsetServer {
    async fn inspect(
        self: Rc<Self>,
        params: headset::InspectParams,
        mut results: headset::InspectResults,
    ) -> capnp::Result<()> {
        if params.get()?.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(LiveEvent::Inspect { reply: reply_tx })
            .map_err(|_| capnp::Error::disconnected("headset render loop disconnected".into()))?;
        let scene = tokio::time::timeout(RENDER_LOOP_REPLY_TIMEOUT, reply_rx)
            .await
            .map_err(|_| capnp::Error::failed("headset render loop inspect timed out".into()))?
            .map_err(|_| capnp::Error::disconnected("headset render loop dropped inspect reply".into()))?;
        set_xr_scene_state(results.get().init_scene(), &scene);
        Ok(())
    }

    async fn apply_command(
        self: Rc<Self>,
        params: headset::ApplyCommandParams,
        mut results: headset::ApplyCommandResults,
    ) -> capnp::Result<()> {
        let p = params.get()?;
        if p.get_wire_version() != XR_WIRE_VERSION {
            return Err(capnp::Error::failed(format!(
                "expected XR wire version {XR_WIRE_VERSION}"
            )));
        }
        let cue_id = p.get_cue_id()?.to_str()?.to_owned();
        let command = parse_xr_command(p.get_command()?)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let reply = if self
            .tx
            .send(LiveEvent::Command {
                cue_id,
                command,
                reply: reply_tx,
            })
            .is_err()
        {
            kaijutsu_types::XrCommandReply::outcome_unknown(
                "headset render loop disconnected before applying command",
            )
        } else {
            match tokio::time::timeout(RENDER_LOOP_REPLY_TIMEOUT, reply_rx).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(_)) => kaijutsu_types::XrCommandReply::outcome_unknown(
                    "headset render loop closed before confirming command outcome",
                ),
                Err(_) => kaijutsu_types::XrCommandReply::outcome_unknown(
                    "headset render loop timed out before confirming command outcome",
                ),
            }
        };
        set_xr_command_reply(results.get().init_outcome(), &reply);
        Ok(())
    }
}

/// Maintain a typed `kaijutsu-xr` (`xr.capnp`) headset channel alongside the
/// read-only `kaijutsu-ui` feed so `kj xr` commands reach the headset directly
/// without any block-stuffed `xr-cmd/1` envelopes.
async fn run_xr_control_channel(ssh_cfg: SshConfig, tx: mpsc::Sender<LiveEvent>) {
    let mut ssh = SshClient::new(ssh_cfg);
    let mut channel = match ssh.connect_subsystem(SSH_XR_SUBSYSTEM).await {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(LiveEvent::Status(format!(
                "kaijutsu-xr control channel unavailable: {e}"
            )));
            return;
        }
    };
    match channel.wait().await {
        Some(russh::ChannelMsg::Success) => {}
        other => {
            let _ = tx.send(LiveEvent::Status(format!(
                "kaijutsu-xr control channel refused: {other:?}"
            )));
            return;
        }
    }
    let (reader, writer) = channel.into_stream().compat().split();
    let network = twoparty::VatNetwork::new(reader, writer, Side::Client, xr_reader_options());
    let mut rpc = RpcSystem::new(Box::new(network), None);
    let host: xr_host::Client = rpc.bootstrap(Side::Server);
    let rpc_task = tokio::task::spawn_local(rpc);

    let headset_client: headset::Client = capnp_rpc::new_client(LiveHeadsetServer {
        tx: tx.clone(),
    });
    let mut attach = host.attach_headset_request();
    {
        let mut p = attach.get();
        p.set_wire_version(XR_WIRE_VERSION);
        p.set_headset(headset_client);
        p.set_instance("kaijutsu-xr");
    }
    match attach.send().promise.await {
        Ok(resp) => {
            let _session = resp.get().ok().and_then(|r| r.get_session().ok());
            let _ = tx.send(LiveEvent::Status(
                "attached typed kaijutsu-xr control channel (v2)".into(),
            ));
            let _ = rpc_task.await;
        }
        Err(e) => {
            let _ = tx.send(LiveEvent::Status(format!(
                "kaijutsu-xr attachHeadset failed: {e}"
            )));
            rpc_task.abort();
        }
    }
}

async fn run_bridge(
    ssh_cfg: SshConfig,
    wanted_track: Option<String>,
    wanted_context: Option<String>,
    tx: mpsc::Sender<LiveEvent>,
) {
    let host_label = format!("{}:{}", ssh_cfg.host, ssh_cfg.port);
    let _ = tx.send(LiveEvent::Status(format!("connecting to {host_label}...")));
    let xr_ssh_cfg = ssh_cfg.clone();
    let xr_tx = tx.clone();
    let _xr_task = tokio::task::spawn_local(async move {
        run_xr_control_channel(xr_ssh_cfg, xr_tx).await;
    });
    let actor = match spawn_actor_thread(ssh_cfg, None, "kaijutsu-xr".into(), false) {
        Ok(h) => h,
        Err(e) => {
            let _ = tx.send(LiveEvent::Status(format!("actor spawn failed: {e}")));
            return;
        }
    };

    let mut events = actor.subscribe_events();
    let mut status_rx = actor.subscribe_status();
    let clock = actor.clock_handle();

    let mut active_target: Option<(String, ContextId)> = None;
    let mut last_abc: Option<String> = None;
    let mut last_snapshot: Option<(usize, usize, usize)> = None;
    let mut last_roster: Vec<PlacedBuddy> = Vec::new();
    let mut score_rx: Option<tokio::sync::mpsc::Receiver<FeedEvent>> = None;
    let mut logged_labels = false;
    let mut refresh = tokio::time::interval(Duration::from_secs(5));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            res = status_rx.recv() => {
                match res {
                    Ok(st) => {
                        if tx.send(LiveEvent::Status(format!("kernel {host_label}: {st:?}"))).is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            res = events.recv() => {
                match res {
                    Ok(ServerEvent::BeatSync { context_id, beat_ref }) => {
                        if let Some((label, target_ctx)) = &active_target
                            && *target_ctx == context_id
                        {
                            let now_ns = clock.now_ns();
                            if let RefDisposition::Fold(at) =
                                beat_ref.disposition(std::time::Instant::now(), now_ns)
                                && tx
                                    .send(LiveEvent::Beat {
                                        track_id: label.clone(),
                                        beat_ref,
                                        at,
                                    })
                                    .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            feed = async {
                match score_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some((label, target_ctx)) = &active_target {
                    match feed {
                        Some(FeedEvent::Changed(_)) | Some(FeedEvent::Resubscribed) => {
                            if let Some(abc) = fetch_latest_abc(&actor, *target_ctx).await
                                && last_abc.as_deref() != Some(abc.as_str())
                            {
                                last_abc = Some(abc.clone());
                                if let Some(title) = abc_title_whisper(&abc) {
                                    let _ = tx.send(LiveEvent::Bubble(BubbleCard::whisper(
                                        label.clone(),
                                        title,
                                    )));
                                }
                                if tx.send(LiveEvent::ScoreAbc {
                                    track_id: label.clone(),
                                    abc,
                                }).is_err() {
                                    return;
                                }
                            }
                        }
                        Some(FeedEvent::Terminated { .. }) | None => {
                            score_rx = actor.subscribe_context(*target_ctx).await.ok();
                        }
                    }
                }
            }
            _ = refresh.tick() => {
                let tracks = actor.list_tracks().await.unwrap_or_default();
                let contexts = actor.list_contexts().await.unwrap_or_default();
                let playing_count = tracks.iter().filter(|t| t.playing).count();
                let snap = (tracks.len(), playing_count, contexts.len());
                if last_snapshot != Some(snap) {
                    last_snapshot = Some(snap);
                    if tx.send(LiveEvent::Snapshot {
                        track_count: tracks.len(),
                        playing_count,
                        context_count: contexts.len(),
                    }).is_err() {
                        return;
                    }
                }

                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let candidates: Vec<EnsembleCandidate> = contexts
                    .iter()
                    .filter(|c| !c.archived)
                    .map(|c| EnsembleCandidate {
                        label: c.label.clone(),
                        activity: match c.live_status {
                            Status::Running => BuddyActivity::Running,
                            Status::Error => BuddyActivity::Waiting,
                            _ => BuddyActivity::Idle,
                        },
                        last_activity_ms: c.last_activity_at.unwrap_or(0),
                    })
                    .collect();
                let roster = build_horizon_roster(&candidates, now_ms);
                if roster != last_roster {
                    last_roster = roster.clone();
                    if tx.send(LiveEvent::Ensemble(roster)).is_err() {
                        return;
                    }
                }

                // Prefer explicit --context, else --track / playing track, else newest astra/banto context.
                let desired: Option<(String, ContextId, String)> = if wanted_context.is_some() {
                    pick_context(&contexts, wanted_context.as_deref()).map(|c| {
                        (
                            c.label.clone(),
                            c.id,
                            format!("context '{}' ({:?})", c.label, c.live_status),
                        )
                    })
                } else if let Some(t) = pick_track(&tracks, wanted_track.as_deref()) {
                    Some((
                        t.id.clone(),
                        t.score_context_id,
                        format!("track '{}' (playing={}, period_us={})", t.id, t.playing, t.period_us),
                    ))
                } else {
                    pick_context(&contexts, None).map(|c| {
                        (
                            c.label.clone(),
                            c.id,
                            format!("context '{}' (fallback, {:?})", c.label, c.live_status),
                        )
                    })
                };

                if let Some((label, target_ctx, desc)) = desired {
                    let changed = active_target
                        .as_ref()
                        .is_none_or(|(_, ctx)| *ctx != target_ctx);
                    if changed {
                        let prev = active_target.as_ref().map(|(_, ctx)| *ctx);
                        let add = vec![target_ctx];
                        let remove = prev.into_iter().collect();
                        let _ = actor.watch_contexts(add, remove).await;
                        if let Some(old_ctx) = prev {
                            actor.unsubscribe_context(old_ctx);
                        }
                        score_rx = actor.subscribe_context(target_ctx).await.ok();
                        active_target = Some((label.clone(), target_ctx));
                        last_abc = None;
                        let _ = tx.send(LiveEvent::Status(format!("watching {desc}")));
                        match fetch_latest_abc(&actor, target_ctx).await {
                            Some(abc) => {
                                last_abc = Some(abc.clone());
                                if let Some(title) = abc_title_whisper(&abc) {
                                    let _ = tx.send(LiveEvent::Bubble(BubbleCard::whisper(
                                        label.clone(),
                                        title,
                                    )));
                                }
                                let _ = tx.send(LiveEvent::ScoreAbc {
                                    track_id: label,
                                    abc,
                                });
                            }
                            None => {
                                let _ = tx.send(LiveEvent::Status(format!(
                                    "'{label}' has no ABC score block yet; keeping current stand score"
                                )));
                            }
                        }
                    } else if let Some(abc) = fetch_latest_abc(&actor, target_ctx).await
                        && last_abc.as_deref() != Some(abc.as_str())
                    {
                        last_abc = Some(abc.clone());
                        if let Some(title) = abc_title_whisper(&abc) {
                            let _ = tx.send(LiveEvent::Bubble(BubbleCard::whisper(
                                label.clone(),
                                title,
                            )));
                        }
                        let _ = tx.send(LiveEvent::ScoreAbc {
                            track_id: label,
                            abc,
                        });
                    }
                } else if !logged_labels && !contexts.is_empty() {
                    logged_labels = true;
                    let sample: Vec<&str> = contexts
                        .iter()
                        .filter(|c| !c.archived)
                        .take(8)
                        .map(|c| c.label.as_str())
                        .collect();
                    let _ = tx.send(LiveEvent::Status(format!(
                        "no matching track/context yet (live sample: {})",
                        sample.join(", ")
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_fenced_abc_picks_latest_valid_block() {
        let md = "intro\n```rust\nfn main() {}\n```\n```abc\nX:1\nT:First\nK:C\nCDEF|\n```\n```abc\nX:2\nT:Lantern Arc\nK:D\nDEFG|\n```\n";
        let got = extract_fenced_abc(md).expect("should extract fenced abc");
        assert!(got.contains("T:Lantern Arc"));
        assert!(!got.contains("T:First"));
        assert!(extract_fenced_abc("```abc\nno key here\n```").is_none());
    }

    #[test]
    fn live_headset_server_routes_commands_through_authoritative_render_gate() {
        use kaijutsu_types::XrCommandOutcome;
        use kaijutsu_wire::{parse_xr_command_reply, parse_xr_scene_state, set_xr_command};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(async {
            let (tx, rx) = mpsc::channel();
            let client: headset::Client = capnp_rpc::new_client(LiveHeadsetServer { tx });

            // Simulated render loop owning the single authoritative HeadsetCommandGate
            // with local B/Esc calm hold engaged first, then released.
            let render_thread = std::thread::spawn(move || {
                let mut gate = HeadsetCommandGate::default();
                gate.set_local_calm_hold(10.0, true);
                let mut step = 0u32;
                while let Ok(ev) = rx.recv() {
                    match ev {
                        LiveEvent::Inspect { reply } => {
                            let _ = reply.send(gate.inspect(10.5));
                        }
                        LiveEvent::Command { command, reply, .. } => {
                            step += 1;
                            let now = match step {
                                1 => 11.0, // local hold still active -> HeldLocal
                                2 => {
                                    gate.set_local_calm_hold(12.0, false);
                                    13.0 // released -> Applied
                                }
                                _ => 13.5, // within 2s AgentGate -> GatedLocal
                            };
                            let (outcome, _) = gate.apply_remote(now, &command);
                            let _ = reply.send(outcome);
                        }
                        _ => {}
                    }
                }
            });

            // 1. Inspect sees local hold active.
            let mut inspect_req = client.inspect_request();
            inspect_req.get().set_wire_version(XR_WIRE_VERSION);
            let scene = parse_xr_scene_state(
                inspect_req.send().promise.await.unwrap().get().unwrap().get_scene().unwrap(),
            )
            .unwrap();
            assert!(scene.local_hold_active && scene.calm);

            // 2. Remote Resume while local calm hold is active -> HeldLocal.
            let mut cmd1 = client.apply_command_request();
            cmd1.get().set_wire_version(XR_WIRE_VERSION);
            cmd1.get().set_cue_id("c1");
            set_xr_command(cmd1.get().init_command(), &WireXrCommand::Resume);
            let rep1 = parse_xr_command_reply(
                cmd1.send().promise.await.unwrap().get().unwrap().get_outcome().unwrap(),
            )
            .unwrap();
            assert_eq!(rep1.outcome, XrCommandOutcome::HeldLocal);

            // 3. After render loop releases local hold -> Applied with dist=7.
            let mut cmd2 = client.apply_command_request();
            cmd2.get().set_wire_version(XR_WIRE_VERSION);
            cmd2.get().set_cue_id("c2");
            set_xr_command(cmd2.get().init_command(), &WireXrCommand::Dist { step: 7 });
            let rep2 = parse_xr_command_reply(
                cmd2.send().promise.await.unwrap().get().unwrap().get_outcome().unwrap(),
            )
            .unwrap();
            assert_eq!(rep2.outcome, XrCommandOutcome::Applied);
            assert_eq!(rep2.scene.as_ref().unwrap().distance_step, 7);

            // 4. Rapid follow-up within 2s -> GatedLocal, dist stays 7.
            let mut cmd3 = client.apply_command_request();
            cmd3.get().set_wire_version(XR_WIRE_VERSION);
            cmd3.get().set_cue_id("c3");
            set_xr_command(cmd3.get().init_command(), &WireXrCommand::Dist { step: 3 });
            let rep3 = parse_xr_command_reply(
                cmd3.send().promise.await.unwrap().get().unwrap().get_outcome().unwrap(),
            )
            .unwrap();
            assert_eq!(rep3.outcome, XrCommandOutcome::GatedLocal);
            assert_eq!(rep3.scene.as_ref().unwrap().distance_step, 7);

            drop(client);
            render_thread.join().unwrap();
        }));
    }
}
