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

use std::sync::mpsc;
use std::time::Duration;

use kaijutsu_audio::{BeatRef, RefDisposition};
use kaijutsu_client::{
    HostKeyPolicy, KeySource, ServerEvent, SshConfig, context_feed::FeedEvent,
    rpc::{ContextInfo, TrackInfo}, spawn_actor_thread,
};
use kaijutsu_types::{BlockQuery, ContentType, ContextId, Status};

use crate::avatar::{BuddyActivity, EnsembleCandidate, PlacedBuddy, build_horizon_roster};
use crate::bubbles::{BubbleCard, abc_title_whisper};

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
            rt.block_on(async move {
                run_bridge(ssh_cfg, wanted_track, wanted_context, tx).await;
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

async fn run_bridge(
    ssh_cfg: SshConfig,
    wanted_track: Option<String>,
    wanted_context: Option<String>,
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
}
