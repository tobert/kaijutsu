//! Kernel work the boards browser and the stage record for the event loop.
//!
//! A key never awaits the kernel: it pushes an [`OverlayWork`] onto
//! [`crate::app::App::overlay_work`], and the loop runs it on its own task
//! (`crate::run`).

/// Kernel work a key asked of the boards browser or the stage
/// ([`crate::app::App::overlay_work`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayWork {
    /// A dashboard jump already has the recent topics and requests its own posts.
    LoadBoards { preserve_topics: bool },
    LoadTopics { board: String },
    LoadPosts { topic_id: String },
    /// Generation keeps a slow read from populating a later dashboard open.
    DashboardRecent { generation: u64 },
    DashboardPreview { generation: u64, topic_id: String },
    /// A verb on one topic (`resolve`, `reopen`, `pin`, `unpin`); `done` is
    /// the status line it earns, and the board's topics reload after it.
    TopicVerb { argv: Vec<String>, verb: String, done: String, reload_board: Option<String> },
    /// A verb that opens the kernel's vi session on a post.
    OpenInVi { argv: Vec<String>, verb: &'static str },
    /// A `kj transport` verb from the stage.
    Transport { argv: Vec<String> },
}

/// The status line a topic verb earns: `reopen` -> "topic reopened".
pub fn topic_verb_done(verb: &str) -> String {
    match verb {
        "resolve" => "topic resolved".to_string(),
        "reopen" => "topic reopened".to_string(),
        "pin" => "topic pinned".to_string(),
        "unpin" => "topic unpinned".to_string(),
        other => format!("topic {other} done"),
    }
}

