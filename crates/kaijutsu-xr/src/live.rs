//! Read-only live kernel bridge for `kaijutsu-xr` (Step 2).
//!
//! Connects via `kaijutsu-client::spawn_actor_thread` with no `user`-key input
//! authority or `xr-helper` context required:
//! - Lists tracks and contexts periodically so new music/peers appear live.
//! - Picks `--track` (or the first playing track, else the first track).
//! - Calls `actor.watch_contexts([score_ctx], [])` so the 1024-slot broadcast
//!   channel is never flooded with unrelated streaming tokens.
//! - Filters `BeatSync` strictly to the active track's `score_context_id` and
//!   validates timestamps against `actor.clock_handle().now_ns()`.
//! - Pulls the latest `ContentType::Abc` block whenever the score changes.

use std::sync::mpsc;
use std::time::Duration;

use kaijutsu_audio::{BeatRef, RefDisposition};
use kaijutsu_client::{
    HostKeyPolicy, KeySource, ServerEvent, SshConfig, context_feed::FeedEvent,
    rpc::TrackInfo, spawn_actor_thread,
};
use kaijutsu_types::{BlockQuery, ContentType, ContextId};

/// Connection options for read-only live attach.
#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub key_source: KeySource,
    pub track: Option<String>,
}

impl LiveConfig {
    pub fn into_ssh_config(self) -> (SshConfig, Option<String>) {
        let cfg = SshConfig {
            host: self.host,
            port: self.port,
            username: self.username,
            key_source: self.key_source,
            host_key_policy: HostKeyPolicy::DefaultKnownHosts,
        };
        (cfg, self.track)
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
}

/// Spawn the background Tokio/RPC bridge thread and return a receiver of
/// [`LiveEvent`]s. Dropping the returned receiver shuts the bridge down cleanly.
pub fn spawn(config: LiveConfig) -> std::io::Result<mpsc::Receiver<LiveEvent>> {
    let (tx, rx) = mpsc::channel();
    let (ssh_cfg, wanted_track) = config.into_ssh_config();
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
            rt.block_on(async move {
                run_bridge(ssh_cfg, wanted_track, tx).await;
            });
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

async fn fetch_latest_abc(
    actor: &kaijutsu_client::ActorHandle,
    score_ctx: ContextId,
) -> Option<String> {
    let blocks = actor
        .get_blocks_query(score_ctx, BlockQuery::All)
        .await
        .ok()?;
    blocks
        .into_iter()
        .rev()
        .find(|b| !b.excluded && b.content_type == ContentType::Abc && !b.content.trim().is_empty())
        .map(|b| b.content)
}

async fn run_bridge(
    ssh_cfg: SshConfig,
    wanted_track: Option<String>,
    tx: mpsc::Sender<LiveEvent>,
) {
    let host_label = format!("{}:{}", ssh_cfg.host, ssh_cfg.port);
    let _ = tx.send(LiveEvent::Status(format!("connecting to {host_label}...")));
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

    let mut active_track: Option<(String, ContextId)> = None;
    let mut last_abc: Option<String> = None;
    let mut score_rx: Option<tokio::sync::mpsc::Receiver<FeedEvent>> = None;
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
                        if let Some((track_id, score_ctx)) = &active_track
                            && *score_ctx == context_id
                        {
                            let now_ns = clock.now_ns();
                            if let RefDisposition::Fold(at) =
                                beat_ref.disposition(std::time::Instant::now(), now_ns)
                                && tx
                                    .send(LiveEvent::Beat {
                                        track_id: track_id.clone(),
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
                if let Some((track_id, score_ctx)) = &active_track {
                    match feed {
                        Some(FeedEvent::Changed(_)) | Some(FeedEvent::Resubscribed) => {
                            if let Some(abc) = fetch_latest_abc(&actor, *score_ctx).await
                                && last_abc.as_deref() != Some(abc.as_str())
                            {
                                last_abc = Some(abc.clone());
                                if tx.send(LiveEvent::ScoreAbc {
                                    track_id: track_id.clone(),
                                    abc,
                                }).is_err() {
                                    return;
                                }
                            }
                        }
                        Some(FeedEvent::Terminated { .. }) | None => {
                            score_rx = actor.subscribe_context(*score_ctx).await.ok();
                        }
                    }
                }
            }
            _ = refresh.tick() => {
                let tracks = actor.list_tracks().await.unwrap_or_default();
                let contexts = actor.list_contexts().await.unwrap_or_default();
                let playing_count = tracks.iter().filter(|t| t.playing).count();
                if tx.send(LiveEvent::Snapshot {
                    track_count: tracks.len(),
                    playing_count,
                    context_count: contexts.len(),
                }).is_err() {
                    return;
                }
                if let Some(picked) = pick_track(&tracks, wanted_track.as_deref()) {
                    let changed = active_track
                        .as_ref()
                        .is_none_or(|(_, ctx)| *ctx != picked.score_context_id);
                    if changed {
                        let prev = active_track.as_ref().map(|(_, ctx)| *ctx);
                        let add = vec![picked.score_context_id];
                        let remove = prev.into_iter().collect();
                        let _ = actor.watch_contexts(add, remove).await;
                        if let Some(old_ctx) = prev {
                            actor.unsubscribe_context(old_ctx);
                        }
                        score_rx = actor.subscribe_context(picked.score_context_id).await.ok();
                        active_track = Some((picked.id.clone(), picked.score_context_id));
                        last_abc = None;
                        let _ = tx.send(LiveEvent::Status(format!(
                            "watching track '{}' (playing={}, period_us={})",
                            picked.id, picked.playing, picked.period_us
                        )));
                        if let Some(abc) = fetch_latest_abc(&actor, picked.score_context_id).await {
                            last_abc = Some(abc.clone());
                            let _ = tx.send(LiveEvent::ScoreAbc {
                                track_id: picked.id.clone(),
                                abc,
                            });
                        }
                    }
                }
            }
        }
    }
}
