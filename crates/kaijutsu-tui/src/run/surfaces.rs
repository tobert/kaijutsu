//! The full-screen surfaces: the editor pushes and the diff viewer.

use kaijutsu_present::diff::{OpenAs, openable_diff};
use anyhow::{Context, Result};
use kaijutsu_client::ServerEvent;
use kaijutsu_types::ContextId;

use crate::app::App;
use crate::bridge::KernelBridge;
use kaijutsu_client::editor_outbox;
use crate::render;
use super::terminal::{TermLock, write_osc52};

use kaijutsu_client::PeerConfig;

use crate::editor::{self, ScreenMode};

// Full-screen surfaces: editor and diff

/// Roster nick, distinct from `kaijutsu-app`.
const PEER_NICK: &str = "kaijutsu-tui";

/// Apply an answer from the editor outbox; forwards this client's yanks over OSC 52
/// (watched sessions do not write to the local clipboard).
pub(super) fn land_editor_answer(app: &mut App, landed: editor_outbox::Landed, term_lock: &TermLock) -> bool {
    land_editor_answer_with(app, landed, |text| write_osc52(term_lock, text))
}

/// [`land_editor_answer`] with the clipboard write passed in.
fn land_editor_answer_with(
    app: &mut App,
    landed: editor_outbox::Landed,
    write_clipboard: impl FnOnce(&str) -> std::io::Result<()>,
) -> bool {
    // The kernel's registers already hold the yank, so a terminal that drops
    // OSC 52 loses only the copy out.
    let mut noted = false;
    if let Some(yank) = &landed.yank
        && let Err(e) = write_clipboard(&yank.text)
    {
        app.note(format!("clipboard write failed: {e}"));
        noted = true;
    }
    let drew = match landed.result {
        Ok(state) => editor::apply_state(app, state),
        Err(message) if editor::is_session_lost(&message) => {
            // A kernel restart: the sessions are in memory and the persisted
            // kernel id is unchanged, so the buffer on screen is dead and
            // typing echoes nothing. Give the conversation back instead of
            // freezing.
            editor::leave_on_session_lost(app, "editor session lost (kernel restarted?); reopen with vi")
        }
        Err(message) => {
            tracing::warn!(session = landed.session, sent = %landed.sent, error = %message, "editor call failed");
            // The alternate screen hides the log, so the status row says it.
            app.note(format!("editor call failed: {message}"));
            true
        }
    };
    drew || noted
}

/// Announce this terminal on the kernel's roster. `vi <path>` and `kj vi`
/// reach it through `onEditorOpen` on the editor subscription, not through the
/// roster, so this is presence only.
pub(super) async fn attach_editor_peer(bridge: &KernelBridge) -> Result<()> {
    bridge
        .actor()
        .attach_peer(PeerConfig {
            // Per-process, so two terminals for one user coexist in the
            // registry instead of evicting each other.
            nick: PEER_NICK.to_string(),
            instance: uuid::Uuid::new_v4().to_string(),
        })
        .await
        .context("attach to the roster")?;
    Ok(())
}

/// Apply an editor push to the screen. Returns whether the frame changed.
///
/// `EditorClosed` is what `:q`/`ZZ`/`ZQ` produce — the kernel alone knows the
/// mode, so it alone decides a quit — and it is what gives the conversation
/// back. A `Reconnected` probes the session with an empty key batch, because a
/// kernel restart leaves the id unknown while the connection looks ordinary.
pub(super) async fn observe_editor_event(bridge: &KernelBridge, app: &mut App, event: &ServerEvent) -> bool {
    if editor::apply_push(app, event) {
        return true;
    }
    match event {
        ServerEvent::Reconnected => {
            let Some(session) = app.screen.editor().map(|s| s.session) else {
                return false;
            };
            // An empty batch applies no keys and mutates nothing; the only
            // thing it can report is whether the session still exists.
            match bridge.actor().editor_keys(session, "").await {
                Ok(_) => false,
                Err(e) if editor::is_session_lost(&e.to_string()) => editor::leave_on_session_lost(
                    app,
                    "editor session lost across the reconnect; reopen with vi",
                ),
                Err(e) => {
                    tracing::warn!(session, error = %e, "editor liveness probe failed");
                    false
                }
            }
        }
        _ => false,
    }
}

/// `Ctrl+A v` — open the diff viewer, or say why it did not.
pub(super) fn act_open_diff(app: &mut App, width: u16) {
    match open_diff(app, width) {
        Some(screen) => {
            app.screen = ScreenMode::Diff(screen);
            app.clear_notice();
        }
        None if app.following() => app.note("no diff block in this context"),
        None => app.note("no diff block at or above this line"),
    }
}

/// The diff at the reader's block (`render::reader_target`), frozen into a
/// screen: the nearest diff block at or above the reader's line while
/// scrolled, the newest on the live tail. The scrolled view is left as it
/// is, so closing the viewer returns the reader to the line they left.
///
/// Nothing on the wire opens a diff view: `kj diff` authors a
/// `ContentType::Diff` block and the client decides, by the rule in
/// [`kaijutsu_present::diff`].
fn open_diff(app: &mut App, width: u16) -> Option<crate::diff::DiffScreen> {
    let target = render::reader_target(app, width, |_, b| {
        openable_diff(b.kind, b.content_type, &b.content).is_some()
    })?;
    let block = app.current_view()?.mirror.block(&target)?;
    let how = openable_diff(block.kind, block.content_type, &block.content)?;
    let title = format!("block #{}", block.id.seq);
    Some(match crate::diff::parse_open(&how, &block.content) {
        Ok(model) => crate::diff::DiffScreen::new(title, &model, &app.palette),
        // A declared diff that will not parse is a visible error, never an
        // empty viewer (`kaijutsu-diff`'s viewer contract).
        Err(e) => {
            crate::diff::DiffScreen::unparsed(title, &e.to_string(), &block.content, &app.palette)
        }
    })
}

/// `Ctrl+A s` — open the ABC sheet music score viewer, or say why it did not.
pub(super) fn act_open_score(app: &mut App, width: u16) {
    match open_score(app, width) {
        Some(screen) => {
            app.screen = ScreenMode::Score(Box::new(screen));
            app.clear_notice();
        }
        None if app.following() => app.note("no ABC score block in this context"),
        None => app.note("no ABC score block at or above this line"),
    }
}

fn open_score(app: &mut App, width: u16) -> Option<crate::score::ScoreScreen> {
    let target = render::reader_target(app, width, |_, b| {
        crate::score::openable_abc(b.content_type, &b.content).is_some()
    })?;
    let block = app.current_view()?.mirror.block(&target)?;
    let how = crate::score::openable_abc(block.content_type, &block.content)?;
    let title = format!("block #{}", block.id.seq);
    let raw = how.source(&block.content).to_string();
    Some(crate::score::ScoreScreen::open(title, raw))
}

/// `--diff <a> [b]` — run `kj diff` in the starting context and freeze its
/// output into the diff screen.
///
/// The kernel's verb is the one source: `kj diff` resolves both sides through
/// `resolve_editor_target`, the same function the vi editor binds with, so the
/// TUI never has its own idea of what document a path names.
pub(super) async fn open_kj_diff(
    bridge: &KernelBridge,
    app: &mut App,
    context_id: ContextId,
    args: &[String],
) -> Result<()> {
    let mut argv = vec!["diff".to_string()];
    argv.extend(args.iter().cloned());
    let title = format!("kj {}", argv.join(" "));
    let result = bridge.execute_kj(context_id, argv).await?;
    if result.exit_code != 0 {
        anyhow::bail!(
            "{title} exited {}: {}",
            result.exit_code,
            result.stderr.trim()
        );
    }
    let how = OpenAs::Declared;
    app.screen = ScreenMode::Diff(match crate::diff::parse_open(&how, &result.stdout) {
        Ok(model) => crate::diff::DiffScreen::new(title, &model, &app.palette),
        Err(e) => {
            crate::diff::DiffScreen::unparsed(title, &e.to_string(), &result.stdout, &app.palette)
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ContextView;
    use crate::copy;
    use crate::run::feeds::tests::watched;
    use kaijutsu_client::ContextMirror;
    use kaijutsu_types::{BlockId, PrincipalId};

    /// An editor call that failed for any reason other than a lost session
    /// shows on the status row, since the alternate screen hides the log.
    #[test]
    fn an_editor_call_lost_with_the_writer_is_noted_on_the_status_row() {
        let mut app = App::new("ann");
        let landed = editor_outbox::Landed {
            session: 4,
            sent: "ab".into(),
            result: Err("the editor writer stopped before this call was answered".into()),
            yank: None,
        };
        assert!(land_editor_answer_with(&mut app, landed, |_| panic!("no yank, no clipboard write")));
        let note = app.notice().unwrap_or_default().to_string();
        assert!(note.contains("editor call failed") && note.contains("writer stopped"), "{note}");
    }

    fn landed_with(yank: Option<kaijutsu_client::EditorYank>) -> editor_outbox::Landed {
        let state = kaijutsu_client::EditorState {
            session: 9, text: "one\n".into(), cursor: 0, mode: None, dirty: false,
            command_line: None, message: None, selection: None,
            path: "/x".into(), arg_index: 0, arg_count: 1,
        };
        editor_outbox::Landed { session: 9, sent: "yy".into(), result: Ok(state), yank }
    }

    /// A yank in the reply to this client's keys reaches the clipboard
    /// write with its text; a reply without one writes nothing; a failed
    /// write says so on the status row and asks for a redraw.
    #[test]
    fn a_yank_in_the_keys_reply_is_written_to_the_clipboard() {
        let mut app = App::new("ann");
        let mut written = Vec::new();
        let yank = kaijutsu_client::EditorYank { text: "one\n".into(), linewise: true };
        land_editor_answer_with(&mut app, landed_with(Some(yank)), |text| {
            written.push(text.to_string());
            Ok(())
        });
        assert_eq!(written, ["one\n"]);

        land_editor_answer_with(&mut app, landed_with(None), |_| panic!("no yank, no clipboard write"));

        let yank = kaijutsu_client::EditorYank { text: "two".into(), linewise: false };
        let redraw = land_editor_answer_with(&mut app, landed_with(Some(yank)), |_| {
            Err(std::io::Error::other("no tty"))
        });
        assert!(redraw, "the status row changed");
        assert!(app.notice().unwrap_or_default().contains("clipboard write failed"));
    }

    /// Two diff blocks with prose between and after; the context on screen.
    fn two_diffs() -> (App, Vec<kaijutsu_types::BlockSnapshot>) {
        use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, ContentType, Role, Status};
        let id = ContextId::new();
        let mk = |seq: u64, kind: BlockKind, text: &str| {
            BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), seq), kind)
                .role(Role::Model)
                .status(Status::Done)
                .content(text)
                .build()
        };
        let diff = |seq: u64, file: &str| {
            let text = format!("--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n-old\n+new\n");
            let mut b = mk(seq, BlockKind::Text, &text);
            b.content_type = ContentType::Diff;
            b
        };
        let long = (0..30).map(|n| format!("prose {n}")).collect::<Vec<_>>().join("\n");
        let blocks = vec![
            mk(1, BlockKind::Text, "first"),
            diff(2, "one.rs"),
            mk(3, BlockKind::Text, &long),
            diff(4, "two.rs"),
            mk(5, BlockKind::Text, &long),
        ];
        let mut app = App::new("ann");
        app.screen_rows = 12;
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(blocks.clone(), 1).expect("snapshot applies");
        app.views.insert(id, ContextView::new(mirror));
        app.switch_to(id);
        (app, blocks)
    }

    fn diff_title(app: &App) -> Option<String> {
        match &app.screen {
            ScreenMode::Diff(screen) => Some(screen.title.clone()),
            _ => None,
        }
    }

    /// Scrolled, `Ctrl+A v` opens the diff at or above the reader's line,
    /// not the newest; on the tail it opens the newest; above every diff it
    /// says so and changes no screen.
    #[test]
    fn the_diff_viewer_opens_on_the_diff_at_or_above_the_reader() {
        let (mut app, blocks) = two_diffs();
        act_open_diff(&mut app, 80);
        assert_eq!(diff_title(&app), Some(format!("block #{}", blocks[3].id.seq)), "the tail: the newest diff");
        app.screen = ScreenMode::Conversation;

        let rows = render::transcript_all_lines(&mut app, 80)
            .iter()
            .map(copy::line_text)
            .collect::<Vec<_>>();
        let row_of = |needle: &str| rows.iter().position(|r| r.contains(needle)).expect(needle);
        let mut scrolled = copy::Scrolled::entering(6);
        scrolled.jump_to(row_of("prose 3"));
        assert!(app.set_scrolled(scrolled));
        act_open_diff(&mut app, 80);
        assert_eq!(diff_title(&app), Some(format!("block #{}", blocks[1].id.seq)), "the diff above the reader, not the newest");
        let place = app.scrolled().map(|s| s.reader_block());
        assert_eq!(place, Some(Some(blocks[2].id)), "opening the viewer left the reader where they were");
        app.screen = ScreenMode::Conversation;
        assert_eq!(render::reader_block(&mut app, 80), Some(blocks[2].id), "and closing it did too");

        app.scrolled_mut().expect("scrolled").jump_to(row_of("first"));
        act_open_diff(&mut app, 80);
        assert!(matches!(app.screen, ScreenMode::Conversation), "nothing opened");
        assert_eq!(app.notice(), Some("no diff block at or above this line"));
    }

    /// The app's rule for what is a diff, through `Ctrl+A v`.
    #[test]
    fn the_diff_viewer_opens_on_the_blocks_the_app_calls_diffs() {
        use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, ContentType, Role, Status};
        const PATCH: &str = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        let fenced = format!("```diff\n{PATCH}```\n");
        let shell = format!("{PATCH}[exit 1]");
        let preamble = format!("here is the change\n{PATCH}");
        let cases = [
            ("a fenced diff in markdown", BlockKind::Text, ContentType::Markdown, &fenced, true),
            ("a shell result with an exit marker", BlockKind::ToolResult, ContentType::Plain, &shell, true),
            ("prose ahead of a patch", BlockKind::Text, ContentType::Plain, &preamble, false),
        ];
        for (case, kind, content_type, text, opens) in cases {
            let id = ContextId::new();
            let mut block = BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 1), kind)
                .role(Role::Model)
                .status(Status::Done)
                .content(text.as_str())
                .build();
            block.content_type = content_type;
            let mut app = App::new("ann");
            app.screen_rows = 12;
            let mut mirror = ContextMirror::new(id);
            mirror.apply_snapshot(vec![block], 1).expect("snapshot applies");
            app.views.insert(id, ContextView::new(mirror));
            app.switch_to(id);
            act_open_diff(&mut app, 80);
            assert_eq!(diff_title(&app).is_some(), opens, "{case}: {:?}", app.notice());
            if let ScreenMode::Diff(screen) = &mut app.screen {
                let drawn = screen
                    .frame(10, &app.palette)
                    .iter()
                    .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
                    .collect::<String>();
                assert!(!drawn.contains("does not parse") && !drawn.contains("[exit 1]"), "{case}: {drawn}");
            }
        }
    }

    /// The workbench authors its live diff as `Role::Asset, BlockKind::Trace,
    /// ContentType::Diff`: `Ctrl+A v` still finds and opens it after traces
    /// are hidden from the default transcript.
    #[test]
    fn a_workbench_trace_diff_stays_openable_with_ctrl_a_v() {
        use kaijutsu_types::{BlockKind, BlockSnapshotBuilder, ContentType, Role, Status};
        const PATCH: &str = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let id = ContextId::new();
        let mut block = BlockSnapshotBuilder::new(BlockId::new(id, PrincipalId::new(), 1), BlockKind::Trace)
            .role(Role::Asset)
            .status(Status::Done)
            .content(PATCH)
            .build();
        block.content_type = ContentType::Diff;
        let mut app = App::new("ann");
        app.screen_rows = 12;
        let mut mirror = ContextMirror::new(id);
        mirror.apply_snapshot(vec![block.clone()], 1).expect("snapshot applies");
        app.views.insert(id, ContextView::new(mirror));
        app.switch_to(id);

        let drawn = render::transcript_all_lines(&mut app, 80)
            .iter()
            .map(copy::line_text)
            .collect::<Vec<_>>();
        assert!(drawn.iter().any(|row| row.contains("+new")), "the typed diff stays inline: {drawn:?}");

        act_open_diff(&mut app, 80);
        assert_eq!(
            diff_title(&app),
            Some(format!("block #{}", block.id.seq)),
            "Ctrl+A v opens the workbench trace diff: {:?}",
            app.notice()
        );
    }

    /// A context with no diff block says so on the tail.
    #[test]
    fn the_diff_viewer_on_a_tail_with_no_diff_says_so() {
        let mut app = App::new("ann");
        let id = ContextId::new();
        watched(&mut app, id);
        app.switch_to(id);
        act_open_diff(&mut app, 80);
        assert!(matches!(app.screen, ScreenMode::Conversation));
        assert_eq!(app.notice(), Some("no diff block in this context"));
    }
}
