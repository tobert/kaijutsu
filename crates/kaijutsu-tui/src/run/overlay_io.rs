//! The kernel calls the boards browser and the stage need, run on their own
//! tasks and landed through the loop.
//!
//! A key records what it wants in [`App::overlay_work`]; [`spawn_overlay_work`]
//! runs each item after the key, and the answer comes back through the loop's
//! `overlay_landed` arm to [`land_overlay`], which folds it into the model
//! without an await and records any follow-up read. Browsing is a read, so
//! every `kj board` call is quiet: it authors no block in the player's
//! context.

use kaijutsu_client::TrackInfo;
use kaijutsu_present::board::{BoardRow, TopicRead, TopicRow, decode_boards, decode_topic_read, decode_topics};
use tokio::sync::mpsc;

use crate::app::App;
use crate::boards::{self, RECENT_BOARD};
use crate::overlay_work::OverlayWork;
use crate::bridge::KernelBridge;

/// What one item of [`OverlayWork`] answered.
pub enum OverlayLanded {
    Boards(Result<Vec<BoardRow>, String>),
    Topics { board: String, result: Result<Vec<TopicRow>, String> },
    Posts { topic_id: String, result: Result<TopicRead, String> },
    TopicVerb { done: String, reload_board: Option<String>, result: Result<(), String> },
    ViOpened(Result<(), String>),
    /// The transport verb's answer, with the tracks read after it ran.
    Transport(Result<Option<Vec<TrackInfo>>, String>),
}

/// Run each item of kernel work a key asked for on its own task.
pub(super) fn spawn_overlay_work(
    bridge: &KernelBridge,
    app: &mut App,
    tx: &mpsc::UnboundedSender<OverlayLanded>,
) {
    let work = std::mem::take(&mut app.overlay_work);
    if work.is_empty() {
        return;
    }
    let Some(ctx) = app.current else {
        if let Some(m) = app.overlay.boards_mut() {
            m.status = Some("no context attached".to_string());
        }
        if app.overlay.stage().is_some() {
            app.note("no context attached");
        }
        return;
    };
    for item in work {
        let bridge = bridge.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let landed = run(&bridge, ctx, item).await;
            // The loop is gone when this fails; nothing is left to show it.
            let _ = tx.send(landed);
        });
    }
}

async fn run(bridge: &KernelBridge, ctx: kaijutsu_types::ContextId, item: OverlayWork) -> OverlayLanded {
    match item {
        OverlayWork::LoadBoards => {
            let argv = vec!["board".into(), "list".into(), "--all".into()];
            OverlayLanded::Boards(read(bridge, ctx, argv).await.and_then(|d| decode_boards(&d).map_err(|e| e.to_string())))
        }
        OverlayWork::LoadTopics { board } => {
            let argv = if board == RECENT_BOARD {
                vec!["board".into(), "recent".into(), "--limit".into(), "50".into()]
            } else {
                vec!["board".into(), "topics".into(), board.clone(), "--status".into(), "all".into(), "--limit".into(), "50".into()]
            };
            let result = read(bridge, ctx, argv).await.and_then(|d| decode_topics(&d).map_err(|e| e.to_string()));
            OverlayLanded::Topics { board, result }
        }
        OverlayWork::LoadPosts { topic_id } => {
            let argv = vec!["board".into(), "read".into(), topic_id.clone(), "--tail".into(), "100".into()];
            let result = read(bridge, ctx, argv).await.and_then(|d| decode_topic_read(&d).map_err(|e| e.to_string()));
            OverlayLanded::Posts { topic_id, result }
        }
        OverlayWork::TopicVerb { argv, verb, done, reload_board } => {
            let result = quiet(bridge, ctx, argv).await.map(|_| ()).map_err(|e| format!("{verb} failed: {e}"));
            OverlayLanded::TopicVerb { done, reload_board, result }
        }
        OverlayWork::OpenInVi { argv, verb } => {
            let result = quiet(bridge, ctx, argv).await.map(|_| ()).map_err(|e| format!("{verb} in vi failed: {e}"));
            OverlayLanded::ViOpened(result)
        }
        OverlayWork::Transport { argv } => {
            let result = match bridge.execute_kj(ctx, argv).await {
                Ok(res) if res.exit_code == 0 => Ok(bridge.actor().list_tracks().await.ok()),
                Ok(res) => {
                    let msg = res.stderr.trim();
                    Err(if msg.is_empty() { format!("kj transport exited {}", res.exit_code) } else { msg.to_string() })
                }
                Err(e) => Err(format!("kj transport failed: {e:#}")),
            };
            OverlayLanded::Transport(result)
        }
    }
}

/// Run a quiet `kj` verb; a nonzero exit is its first stderr line.
async fn quiet(
    bridge: &KernelBridge,
    ctx: kaijutsu_types::ContextId,
    argv: Vec<String>,
) -> Result<kaijutsu_client::rpc::KjExecutionResult, String> {
    let res = bridge.execute_kj_quiet(ctx, argv).await.map_err(|e| format!("{e:#}"))?;
    if res.exit_code != 0 {
        let why = res.stderr.lines().next().unwrap_or("").trim();
        return Err(if why.is_empty() { format!("exited {}", res.exit_code) } else { why.to_string() });
    }
    Ok(res)
}

/// Run a quiet `kj board` read and take its structured `.data`.
async fn read(
    bridge: &KernelBridge,
    ctx: kaijutsu_types::ContextId,
    argv: Vec<String>,
) -> Result<serde_json::Value, String> {
    quiet(bridge, ctx, argv).await?.data.ok_or_else(|| "the board read returned no data".to_string())
}

/// Fold one answer into the app. No await: this runs on the loop. Returns
/// whether anything on screen changed.
pub(super) fn land_overlay(app: &mut App, landed: OverlayLanded) -> bool {
    match landed {
        OverlayLanded::Boards(result) => {
            let Some(m) = app.overlay.boards_mut() else { return false };
            match result {
                Ok(rows) => {
                    m.set_boards(boards::board_entries(&rows));
                    if let Some(board) = m.selected_board().map(|b| b.handle.clone()) {
                        app.overlay_work.push(OverlayWork::LoadTopics { board });
                    }
                }
                // A caller with no personal boards still has the virtual
                // `recent` view.
                Err(why) => {
                    m.set_boards(boards::board_entries(&[]));
                    m.status = Some(why);
                    app.overlay_work.push(OverlayWork::LoadTopics { board: RECENT_BOARD.to_string() });
                }
            }
            true
        }
        OverlayLanded::Topics { board, result } => {
            let Some(m) = app.overlay.boards_mut() else { return false };
            // The selection moved on while this read ran: its answer is for
            // a board no longer shown.
            if m.selected_board().map(|b| b.handle.as_str()) != Some(board.as_str()) {
                return false;
            }
            match result {
                Ok(rows) => {
                    m.set_topics(boards::topic_entries(&rows, board == RECENT_BOARD));
                    if let Some(topic_id) = m.selected_topic().map(|t| t.id.clone()) {
                        app.overlay_work.push(OverlayWork::LoadPosts { topic_id });
                    }
                }
                Err(why) => {
                    m.set_topics(Vec::new());
                    m.status = Some(why);
                }
            }
            true
        }
        OverlayLanded::Posts { topic_id, result } => {
            let Some(m) = app.overlay.boards_mut() else { return false };
            if m.selected_topic().map(|t| t.id.as_str()) != Some(topic_id.as_str()) {
                return false;
            }
            match result {
                Ok(read) => m.set_posts(&read, kaijutsu_types::now_millis()),
                Err(why) => {
                    m.clear_posts();
                    m.status = Some(why);
                }
            }
            true
        }
        OverlayLanded::TopicVerb { done, reload_board, result } => {
            let Some(m) = app.overlay.boards_mut() else { return false };
            match result {
                Ok(()) => {
                    if let Some(board) = reload_board {
                        app.overlay_work.push(OverlayWork::LoadTopics { board });
                        m.after_reload = Some(done.clone());
                    }
                    m.status = Some(done);
                }
                Err(why) => m.status = Some(why),
            }
            true
        }
        OverlayLanded::ViOpened(result) => {
            let Some(m) = app.overlay.boards_mut() else { return false };
            // The kernel's `open_editor` peer signal switches the screen to
            // the editor; a refusal is the only thing to say here.
            m.status = result.err();
            true
        }
        OverlayLanded::Transport(result) => {
            match result {
                Ok(tracks) => {
                    if let Some(tracks) = tracks {
                        app.tracks = tracks.iter().map(crate::picker::track_row_from).collect();
                        app.track_infos = tracks;
                    }
                    app.roster_changed = true;
                }
                Err(why) => app.note(why),
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay_work::topic_verb_done;
    use kaijutsu_present::board::PostRow;

    fn topic_row(id: &str) -> TopicRow {
        TopicRow {
            id: id.to_string(),
            document_id: id.repeat(4),
            board_id: "b".repeat(32),
            board: "coder/notes".to_string(),
            slug: format!("slug-{id}"),
            path: format!("coder/notes/slug-{id}"),
            title: "T".to_string(),
            status: "open".to_string(),
            locked: false,
            tags: Vec::new(),
            post_count: 1,
            last_post_at: 0,
            age: "now".to_string(),
        }
    }

    fn read_of(short: &str) -> TopicRead {
        TopicRead {
            document_id: short.repeat(4),
            short_id: short.to_string(),
            board_id: "b".repeat(32),
            slug: "s".to_string(),
            title: "T".to_string(),
            status: "open".to_string(),
            locked: false,
            tags: Vec::new(),
            post_count: 1,
            posts: vec![PostRow {
                number: 1,
                block_id: "b1".to_string(),
                author: "amy".to_string(),
                author_id: "a".repeat(32),
                created_at: 0,
                status: "done".to_string(),
                excluded: false,
                parent_number: None,
                text: "hi".to_string(),
            }],
        }
    }

    fn app_with_boards() -> App {
        let mut app = App::new("amy");
        let mut m = boards::BoardsModel::new();
        m.set_boards(boards::board_entries(&[]));
        app.overlay = crate::app::Overlay::Boards(m);
        app
    }

    #[test]
    fn a_reopened_topic_says_reopened() {
        assert_eq!(topic_verb_done("reopen"), "topic reopened");
        assert_eq!(topic_verb_done("resolve"), "topic resolved");
        assert_eq!(topic_verb_done("pin"), "topic pinned");
        assert_eq!(topic_verb_done("unpin"), "topic unpinned");
    }

    #[test]
    fn a_topic_list_for_a_board_no_longer_selected_is_dropped() {
        let mut app = app_with_boards();
        let landed = OverlayLanded::Topics { board: "coder/notes".to_string(), result: Ok(vec![topic_row("a1b2c3d4")]) };
        assert!(!land_overlay(&mut app, landed));
        assert!(app.overlay.boards().unwrap().topics.is_empty());
        assert!(app.overlay_work.is_empty());
    }

    #[test]
    fn topics_landing_asks_for_the_selected_topics_posts() {
        let mut app = app_with_boards();
        let landed = OverlayLanded::Topics { board: RECENT_BOARD.to_string(), result: Ok(vec![topic_row("a1b2c3d4")]) };
        assert!(land_overlay(&mut app, landed));
        assert_eq!(app.overlay_work, vec![OverlayWork::LoadPosts { topic_id: "a1b2c3d4".to_string() }]);
    }

    #[test]
    fn posts_for_a_topic_no_longer_selected_are_dropped() {
        let mut app = app_with_boards();
        land_overlay(
            &mut app,
            OverlayLanded::Topics { board: RECENT_BOARD.to_string(), result: Ok(vec![topic_row("a1b2c3d4")]) },
        );
        assert!(!land_overlay(&mut app, OverlayLanded::Posts { topic_id: "ffffffff".to_string(), result: Ok(read_of("ffffffff")) }));
        assert!(!app.overlay.boards().unwrap().posts_loaded);
        assert!(land_overlay(&mut app, OverlayLanded::Posts { topic_id: "a1b2c3d4".to_string(), result: Ok(read_of("a1b2c3d4")) }));
        assert_eq!(app.overlay.boards().unwrap().posts.len(), 1);
    }

    #[test]
    fn a_failed_board_list_falls_back_to_recent_with_the_reason() {
        let mut app = App::new("amy");
        app.overlay = crate::app::Overlay::Boards(boards::BoardsModel::new());
        assert!(land_overlay(&mut app, OverlayLanded::Boards(Err("not allowed".to_string()))));
        let m = app.overlay.boards().unwrap();
        assert_eq!(m.boards.len(), 1);
        assert_eq!(m.boards[0].handle, RECENT_BOARD);
        assert_eq!(m.status.as_deref(), Some("not allowed"));
        assert_eq!(app.overlay_work, vec![OverlayWork::LoadTopics { board: RECENT_BOARD.to_string() }]);
    }
}
