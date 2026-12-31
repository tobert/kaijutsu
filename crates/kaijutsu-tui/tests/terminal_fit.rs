//! Terminal-fit integration probes: the real `kaijutsu-tui` binary in a pty
//! against an in-process ephemeral kernel (`support::EphemeralServer`).
//!
//! Each probe runs serially (`support::serial`) with its own kernel, tempdir,
//! and pty. Run with `cargo test -p kaijutsu-tui --test terminal_fit`.
//! Startup transcripts contain the `coder` create-time rc lifecycle blocks.

mod support;

use std::time::Duration;

use support::{
    EphemeralServer, TuiSession, contexts_and_performers, drift_into_a_root_console, marked_rows, reader_rows, serial, write_ephemeral_key,
};

/// How long to wait for the client to connect and render its first frame.
/// The ephemeral server boots in well under a second; this is generous for
/// a loaded CI box, not a measurement of steady-state latency.
const CONNECT: Duration = Duration::from_secs(15);

fn spawn_session(rows: u16, cols: u16) -> (EphemeralServer, tempfile::TempDir, TuiSession) {
    spawn_session_with_env(rows, cols, &[])
}

fn spawn_session_with_env(rows: u16, cols: u16, env: &[(&str, &str)]) -> (EphemeralServer, tempfile::TempDir, TuiSession) {
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("tempdir for the ephemeral key");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let session = TuiSession::spawn_with_env(server.addr, &key_path, rows, cols, env);
    (server, key_dir, session)
}

fn spawn_debug_session(rows: u16, cols: u16) -> (EphemeralServer, tempfile::TempDir, TuiSession) {
    spawn_session_with_env(rows, cols, &[("RUST_LOG", "warn,kaijutsu_tui=debug")])
}

/// Type `:q` and wait for the client to exit.
/// `Esc` goes separately because crossterm parses `ESC` + byte together as `Alt+<byte>`.
fn quit(session: &mut TuiSession) {
    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send(":q\r");
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit: {}", session.dump("still running")));
    assert!(status.success(), "kaijutsu-tui exited with {status:?}: {}", session.dump("after :q"));
}

/// Wait for the compose prompt (`crate::compose::PROMPT`, `❯ `) to appear
/// anywhere on screen — the one thing that only renders once the client has
/// attached to a context and drawn its first live frame.
fn wait_for_attach(session: &TuiSession) {
    let attached = session.wait_until(CONNECT, |screen| screen_contains(screen, '❯'));
    assert!(attached, "{}", session.dump("never attached"));
}

fn screen_contains(screen: &vt100::Screen, needle: char) -> bool {
    screen.rows(0, screen.size().1).any(|line| line.contains(needle))
}

fn screen_contains_str(screen: &vt100::Screen, needle: &str) -> bool {
    screen.rows(0, screen.size().1).any(|line| line.contains(needle))
}

/// Row index of the compose prompt (`❯`) — the first row of the live region
/// whenever the picker is not open.
fn compose_row(rows: &[String]) -> Option<usize> {
    rows.iter().position(|l| l.contains('❯'))
}

/// A dashboard heading, not a context label or a transcript preview.
fn picker_row(rows: &[String]) -> Option<usize> {
    rows.iter().position(|l| l.starts_with("Roster ·"))
}

// a. Startup draws the transcript and the band at 80x24

#[test]
fn startup_draws_the_transcript_and_the_band() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    let settled = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, 80).collect();
        compose_row(&rows) == Some(22)
    });
    assert!(settled, "{}", session.dump("startup"));

    let rows = session.screen_text();
    assert_eq!(rows.len(), 24, "{}", session.dump("startup"));
    assert!(!rows[23].trim().is_empty(), "expected the status line on the last row:\n{}", session.dump("startup"));
    assert!(rows[21].contains('─'), "expected the separator row over the draft:\n{}", session.dump("startup"));

    // The draft is on screen exactly once, and the transcript above it
    // carries the lifecycle's own blocks.
    assert_eq!(
        rows.iter().filter(|l| l.contains('\u{276f}')).count(),
        1,
        "the band renders once:\n{}",
        session.dump("startup")
    );
    assert!(
        rows[..20].iter().any(|l| !l.trim().is_empty()),
        "the transcript area is empty:\n{}",
        session.dump("startup")
    );

    // No row's rendered content is wider than the terminal.
    for line in &rows {
        assert!(line.chars().count() <= 80, "row spilled past 80 cols: {line:?}");
    }
}

// b. Typing lands in compose

#[test]
fn typing_lands_on_the_compose_row() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("ihello"); // `i`: a fresh draft rests in normal mode

    let ok = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains('❯') && line.contains("hello"))
    });
    assert!(ok, "{}", session.dump("after typing hello"));
}

/// A burst of typing reaches the kernel's draft whole and in typed order,
/// backspaces included. The key path queues each edit without waiting for
/// the kernel (`kaijutsu_client::draft_outbox`), so this probes that the queue keeps
/// order end to end and that the kernel's echo of the draft never rewinds
/// the line on screen.
#[test]
fn a_burst_of_typing_reaches_the_kernel_draft_in_order() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // One write, so the client reads the keys as fast as its reader can.
    session.send("ithe quick brown fox jumps over the lazy dog\x7f\x7f\x7fcat, typed fast");
    let expected = "the quick brown fox jumps over the lazy cat, typed fast";

    let on_screen = |screen: &vt100::Screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains('❯') && line.contains(expected))
    };
    assert!(session.wait_until(Duration::from_secs(5), on_screen), "{}", session.dump("after the burst"));

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut drafts = support::kernel_drafts(&server);
    while !drafts.iter().any(|d| d == expected) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        drafts = support::kernel_drafts(&server);
    }
    assert!(drafts.iter().any(|d| d == expected), "kernel drafts: {drafts:?}");

    // The echo has had time to land; the line still reads as typed.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        session.screen_text().iter().any(|line| line.contains('❯') && line.contains(expected)),
        "{}",
        session.dump("after the echo")
    );
}

/// A raw burst longer than one 1024-byte read reaches the draft whole.
#[test]
fn a_burst_longer_than_one_read_reaches_the_draft_whole() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 250);
    wait_for_attach(&session);

    let typed = format!("{}endmark", "word ".repeat(300));
    session.send(&format!("i{typed}"));
    let whole = session.wait_until(Duration::from_secs(15), |screen| screen_contains_str(screen, "endmark"));
    assert!(whole, "the burst stopped short: {}", session.dump("after a 1500-byte burst"));
}

/// A submit right behind a burst carries every keystroke: the client flushes
/// its queued draft edits before the kernel snapshots the draft. The server
/// is paused until the client handles `Enter`, so the edits are still in
/// flight when the submit starts.
///
/// The context gets a performer so the submit commits; the ephemeral
/// kernel has no model, so the turn then fails to start, after the user
/// message this probe reads has landed.
#[test]
fn a_submit_right_after_typing_carries_every_keystroke() {
    let _serial = serial();
    let (server, key_dir, session) = spawn_debug_session(24, 80);
    wait_for_attach(&session);
    support::cast_a_performer(&server);

    // Keep draft edits in flight until the local editor has handled the burst.
    let pause = server.pause();
    let typed = format!("{}endmark", "word ".repeat(200));
    session.send(&format!("i{typed}"));
    // The screen answers from the local buffer, well ahead of the kernel.
    let echoed = session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "endmark"));
    assert!(echoed, "{}", session.dump("after the burst"));
    // `Esc` on its own, so it is not read with the next byte as `Alt+`.
    session.send("\x1b");
    let normal = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "│  NORMAL"));
    assert!(normal, "{}", session.dump("after Esc"));
    session.send("\r");
    let log = TuiSession::log_path(&key_dir.path().join("id_ed25519"));
    let submitted = session.wait_until(Duration::from_secs(10), |_| {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains("submitting the draft"))
    });
    assert!(submitted, "{}", session.dump("waiting for submit"));
    drop(pause);

    // Submitted: the band is back to one empty draft line, the transcript
    // above it ends with the whole text, and the kernel's draft is empty.
    let recorded = session.wait_until(Duration::from_secs(15), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        compose_row(&rows).is_some_and(|draft| rows[..draft].iter().any(|l| l.contains("endmark")))
    });
    assert!(recorded, "the user message lacks the last keystrokes: {}", session.dump("after submit"));
    let drafts = support::kernel_drafts(&server);
    assert!(drafts.iter().all(|d| d.is_empty()), "keystrokes outlived the submit: {drafts:?}");
}

// c. The picker is an overlay and leaves the transcript intact

#[test]
fn the_picker_opens_as_an_overlay_and_leaves_the_transcript_intact() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // A row worth watching in the transcript: blank rows would make a
    // lost redraw invisible.
    session.send(":!echo marker-row\r");
    let marked = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, 80).collect();
        compose_row(&rows) == Some(22) && rows[..21].iter().any(|r| r.contains("marker-row"))
    });
    assert!(marked, "no transcript row landed above the band: {}", session.dump("marker"));
    let before = session.screen_text();
    let marker_idx = before[..21]
        .iter()
        .position(|r| r.contains("marker-row"))
        .expect("marker row index");

    // Ctrl+A, then `"` — opens the full-screen context browser.
    session.send("\x01\"");
    let opened = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "Roster ·") && screen_contains_str(screen, "Boards ·")
    });
    assert!(opened, "picker never opened: {}", session.dump("picker open"));

    let open_rows = session.screen_text();
    assert!(open_rows[0].starts_with("Roster ·"), "header is on row 0: {}", session.dump("picker open"));
    assert!(picker_row(&open_rows).is_some(), "picker's Roster heading is drawn");
    assert!(compose_row(&open_rows).is_none(), "full-screen picker hides the compose band: {}", session.dump("picker open"));
    assert!(
        !open_rows[23].trim().is_empty(),
        "the key-hints footer is on the last row: {}",
        session.dump("picker open")
    );

    // Esc closes it (`picker.rs`: `KeyCode::Esc => Outcome::Dismiss`).
    session.send("\x1b");
    let closed = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "Roster ·") && screen_contains(screen, '\u{276f}')
    });
    assert!(closed, "picker never closed: {}", session.dump("picker close"));

    let after = session.screen_text();
    assert_eq!(
        after[marker_idx].trim_end(),
        before[marker_idx].trim_end(),
        "the transcript row did not come back:\n{}",
        session.dump("after closing picker")
    );
    assert_eq!(compose_row(&after), Some(22), "the band is where it was: {}", session.dump("after closing picker"));
    for marker in ["Roster ·", "Boards ·"] {
        assert!(
            !after.iter().any(|l| l.contains(marker)),
            "the picker's own UI (\"{marker}\") is still on screen after closing it:\n{}",
            session.dump("after closing picker")
        );
    }
}

/// `Ctrl+A b` opens the full-screen message board browser, and `q` closes it
/// back to the conversation.
#[test]
fn ctrl_a_b_opens_and_closes_the_boards_browser() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 96);
    wait_for_attach(&session);

    session.send("\x01b");
    let opened = session.wait_until(Duration::from_secs(10), |screen| {
        screen_contains_str(screen, "BOARDS") && screen_contains_str(screen, "TOPICS")
    });
    assert!(opened, "boards browser never opened: {}", session.dump("boards open"));

    let open_rows = session.screen_text();
    assert!(open_rows[0].contains("BOARDS"), "header on row 0: {}", session.dump("boards open"));
    assert!(compose_row(&open_rows).is_none(), "full-screen boards hides compose: {}", session.dump("boards open"));

    session.send("q");
    let closed = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "TOPICS") && screen_contains(screen, '\u{276f}')
    });
    assert!(closed, "boards browser never closed: {}", session.dump("boards close"));
}

/// Browsing boards is a read: it must author no block in the player's
/// context (`execute_kj_quiet`, not `execute_kj`).
#[test]
fn browsing_boards_authors_no_blocks() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 96);
    wait_for_attach(&session);
    let before = support::kernel_block_count(&server);

    session.send("\x01b");
    let loaded = session.wait_until(Duration::from_secs(10), |screen| {
        screen_contains_str(screen, "BOARDS") && !screen_contains_str(screen, "loading boards")
    });
    assert!(loaded, "boards never finished loading: {}", session.dump("boards load"));
    session.send("j");
    session.send("r");
    std::thread::sleep(Duration::from_millis(500));

    assert_eq!(
        support::kernel_block_count(&server),
        before,
        "browsing boards authored blocks in the player's context: {}",
        session.dump("boards browse")
    );
}

// ────────────────────────────────────────────────────────────────────────────
// c2. The ledger view grows the viewport and keeps its key line on screen

/// The ledger keeps its key-hints line (`Enter show ... Esc back`) on screen.
#[test]
fn the_ledger_view_keeps_its_key_hints_line_on_screen() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // Ctrl+A, then `l` — opens the ledger (`crates/kaijutsu-tui/src/keys.rs`
    // `ctrl_a_l_opens_the_ledger`).
    session.send("\x01l");
    let opened = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "LEDGER"));
    assert!(opened, "ledger never opened: {}", session.dump("ledger open"));

    let rows = session.screen_text();
    assert!(
        rows.iter().any(|l| l.contains("Enter show") && l.contains("Esc back")),
        "the ledger's key-hints line is not on screen:\n{}",
        session.dump("ledger open")
    );

    // Esc closes it, the same as the picker (`asks::LedgerAction::Back`).
    session.send("\x1b");
    let closed = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "LEDGER") && screen_contains(screen, '❯')
    });
    assert!(closed, "ledger never closed: {}", session.dump("ledger close"));
}

// c3. Scrolling the transcript is copy mode

/// A word the filler repeats, so a probe can tell transcript rows from the
/// band at a glance.
const FILLER: &str = "scrollme";

/// Fill the transcript past one screenful, so there is something to scroll.
///
/// Three `:!echo` statements of forty short words: each one lands a wrapped
/// statement block and a wrapped result, which is a dozen rows a round at
/// eighty columns.
fn fill_transcript(session: &TuiSession) {
    let half = vec![FILLER; 20].join(" ");
    for round in 0..3 {
        session.send("\x1b");
        std::thread::sleep(Duration::from_millis(150));
        // The round's own word sits in the middle, far enough in that the
        // divider's truncated command line cannot carry it: a probe that
        // searches for it lands on a wrapped body row with more rows under
        // it, never on a divider.
        session.send(&format!(":!echo {half} mid{round} {half}\r"));
        let landed = session.wait_until(Duration::from_secs(20), |screen| {
            screen.rows(0, screen.size().1).filter(|l| l.contains(&format!("mid{round}"))).count() >= 2
        });
        assert!(landed, "filler round {round} never landed: {}", session.dump("fill_transcript"));
    }
    // The band settles once the last result stops streaming; a probe that
    // read the rows mid-stream would call a stream a scroll.
    std::thread::sleep(Duration::from_millis(700));
}

/// The transcript rows, trailing blanks trimmed: a repaint leaves the cells
/// a highlighted row cleared, and that is not a scroll.
fn transcript_rows(session: &TuiSession) -> Vec<String> {
    session.screen_text()[..TRANSCRIPT_ROWS].iter().map(|l| l.trim_end().to_string()).collect()
}

/// How many lines the transcript moved up between two readings: the offset
/// `k` where the new rows are the old ones shifted down by `k`. `None` when
/// the two do not overlap that way at all.
fn rows_shifted_up(before: &[String], after: &[String]) -> Option<usize> {
    (0..before.len()).find(|&k| after[k..] == before[..before.len() - k])
}

/// Rows of the transcript area — everything above the band at 24x80.
const TRANSCRIPT_ROWS: usize = 21;

/// Whether the transcript area holds `needle`. Scoped to the rows above the
/// band, so the `:` bar and the status row cannot answer for it.
fn transcript_holds(screen: &vt100::Screen, needle: &str) -> bool {
    screen.rows(0, screen.size().1).take(TRANSCRIPT_ROWS).any(|l| l.contains(needle))
}

/// The `line N/M` readout on the band's status row, parsed.
fn readout(session: &TuiSession) -> Option<(usize, usize)> {
    let rows = session.screen_text();
    let at = rows[23].find("line ")? + "line ".len();
    let figure = rows[23][at..].split_whitespace().next()?;
    let (n, m) = figure.split_once('/')?;
    Some((n.parse().ok()?, m.parse().ok()?))
}

/// Wait for the scrolled hint to take the band's status row, and assert the
/// readout names a real position rather than the frame before's `line 0/0`.
/// The `line N/M` readout once it holds still. Blocks that land after the
/// scroll, such as a fork's own result, grow `M` under a reader who has not
/// moved, and a frame is drawn as soon as a key is handled, so the first
/// scrolled frame can precede them.
fn settled_readout(session: &TuiSession) -> (usize, usize) {
    let mut last = readout(session).expect("a readout while scrolled");
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(250));
        let now = readout(session).expect("a readout while scrolled");
        if now == last {
            return now;
        }
        last = now;
    }
    panic!("the readout never settled: {}", session.dump("settling"));
}

fn wait_for_scrolled(session: &TuiSession, label: &str) {
    let scrolled = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(scrolled, "the transcript never left the tail: {}", session.dump(label));
    let (n, m) = readout(session)
        .unwrap_or_else(|| panic!("no line N/M readout: {}", session.dump(label)));
    assert!(n >= 1 && m >= 1, "the readout says {n}/{m}: {}", session.dump(label));
    assert!(n <= m, "the reader is past the end at {n}/{m}: {}", session.dump(label));
}

/// Send one mouse wheel-up tick (three `Up` arrows on the alternate screen).
fn wheel_up(session: &TuiSession) {
    session.send("\x1b[A\x1b[A\x1b[A");
}

/// Three `Up`s leave the live tail and show the hint; `q` returns to the tail.
#[test]
fn the_wheel_as_arrows_leaves_the_tail_and_q_returns() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    fill_transcript(&session);

    let before = transcript_rows(&session);
    wheel_up(&session);
    wait_for_scrolled(&session, "after three Up");

    // One wheel tick is three `Up` presses and moves the screen three lines:
    // the arrows scroll the view, they do not walk a cursor up it. The hint
    // appears on the first press, so wait for all three to land rather than
    // reading the frame between them.
    let three = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> =
            screen.rows(0, screen.size().1).take(TRANSCRIPT_ROWS).map(|l| l.trim_end().to_string()).collect();
        rows_shifted_up(&before, &rows) == Some(3)
    });
    assert!(
        three,
        "the transcript did not scroll three lines (shifted {:?}): {}",
        rows_shifted_up(&before, &transcript_rows(&session)),
        session.dump("scrolled")
    );
    let after = session.screen_text();
    assert!(
        compose_row(&after).is_some(),
        "the draft is drawn live while scrolled: {}",
        session.dump("scrolled")
    );
    assert!(
        after[23].contains("q leave") && after[23].contains("line "),
        "the hint is not on the band's status row: {}",
        session.dump("scrolled")
    );

    session.send("q");
    let back = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "q leave")
    });
    assert!(back, "q did not return to the tail: {}", session.dump("after q"));
}

/// The wheel scrolls a live INSERT draft's transcript without moving the
/// cursor: a given long single-line draft soft-wraps, `j` still edits its end
/// while earlier transcript rows stay visible, and `Esc` returns live/normal.
#[test]
fn wheel_as_arrows_scrolls_while_editing_a_long_wrapped_draft_then_esc_returns_live_normal() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    fill_transcript(&session);

    let transcript_of = |rows: &[String]| -> Vec<String> {
        let end = compose_row(rows).expect("compose row") - 1;
        rows[..end].iter().map(|l| l.trim_end().to_string()).collect()
    };

    // One logical line, wider than the screen, typed in INSERT.
    let draft = format!("{}drafttail", "a".repeat(120));
    session.send(&format!("i{draft}"));
    let inserted = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "drafttail") && screen_contains_str(screen, "│  INSERT")
    });
    assert!(inserted, "the long INSERT draft never landed: {}", session.dump("long draft"));
    let rows = session.screen_text();
    let prompt = compose_row(&rows).expect("compose row");
    assert!(
        rows[prompt + 1].contains("drafttail"),
        "the single-line draft did not soft-wrap: {}",
        session.dump("long draft")
    );
    let tail = transcript_of(&rows);
    let before = tail.clone();

    wheel_up(&session);
    let three = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        rows_shifted_up(&before, &transcript_of(&rows)) == Some(3)
    });
    assert!(
        three,
        "the wheel did not show earlier transcript rows while editing: {}",
        session.dump("wheel while editing")
    );
    let scrolled = transcript_of(&session.screen_text());
    assert!(
        session.screen_text().iter().any(|l| l.contains("drafttail")),
        "the draft is still drawn while scrolled: {}",
        session.dump("wheel while editing")
    );

    // `j` is a copy-mode motion, but the draft still owns the keyboard.
    session.send("j");
    let typed_j = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "drafttailj"));
    assert!(typed_j, "j did not edit the draft at its existing point: {}", session.dump("after j"));
    assert_eq!(
        transcript_of(&session.screen_text()),
        scrolled,
        "typing j moved or snapped the transcript: {}",
        session.dump("after j")
    );

    session.send("\x1b");
    let live_normal = session.wait_until(Duration::from_secs(5), |screen| {
        if !screen_contains_str(screen, "│  NORMAL") {
            return false;
        }
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        transcript_of(&rows) == tail
    });
    assert!(
        live_normal,
        "Esc did not return to the live tail in normal mode: {}",
        session.dump("after Esc")
    );
}

/// `Space` snaps back to the tail without marking, and keys after it type at the tail.
#[test]
fn space_snaps_to_the_tail_and_typing_lands_in_the_draft() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    fill_transcript(&session);

    let tail = transcript_rows(&session);
    wheel_up(&session);
    wait_for_scrolled(&session, "after three Up");

    // `v` paints the marked line, so "Space did not mark" is something the
    // screen can actually be asked. `j` moves off it, since the reader's own
    // row is painted as the reader's rather than as marked.
    session.send("vj");
    let marked = session.wait_until(Duration::from_secs(5), |screen| {
        !marked_rows(screen, TRANSCRIPT_ROWS).is_empty()
    });
    assert!(marked, "`v` painted no row: {}", session.dump("after v"));
    session.send("\x1b");
    let unmarked = session.wait_until(Duration::from_secs(5), |screen| {
        !screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(unmarked, "Esc did not return to the tail: {}", session.dump("after Esc"));

    wheel_up(&session);
    wait_for_scrolled(&session, "after the second tick");
    session.send(" ");
    let snapped = session.wait_until(Duration::from_secs(5), |screen| {
        !screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(snapped, "Space did not snap to the tail: {}", session.dump("after Space"));
    assert_eq!(
        tail,
        transcript_rows(&session),
        "the snap did not put the transcript back on the tail: {}",
        session.dump("after Space")
    );

    // Back off the tail: nothing is marked, so Space marked nothing.
    session.send("\x01[");
    wait_for_scrolled(&session, "after re-entry");
    assert_eq!(
        session.marked_rows(TRANSCRIPT_ROWS),
        Vec::<usize>::new(),
        "Space started a mark instead of snapping: {}",
        session.dump("after re-entry")
    );
    session.send("q");
    let back = session.wait_until(Duration::from_secs(5), |screen| {
        !screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(back, "q did not return to the tail: {}", session.dump("after q"));

    session.send("ihello");
    let typed = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        compose_row(&rows).is_some_and(|i| rows[i].contains("hello"))
    });
    assert!(typed, "typing after the snap never reached the draft: {}", session.dump("after typing"));
}

/// `v`, `j`, `y` copies two lines over OSC 52 and into vi registers; `Ctrl+A ]` pastes them.
#[test]
fn v_then_j_then_y_copies_two_lines_over_osc52_and_into_the_vi_registers() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    fill_transcript(&session);
    assert!(session.clipboard().is_empty(), "nothing has been yanked yet");

    wheel_up(&session);
    wait_for_scrolled(&session, "before the yank");

    // `/` searches the whole transcript, not only what is on screen, and it
    // moves the reader onto a row that holds the needle.
    session.send("/mid0\r");
    let found = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        reader_rows(screen, TRANSCRIPT_ROWS)
            .first()
            .is_some_and(|&row| rows[row].contains("mid0"))
    });
    assert!(found, "the search did not put the reader on a matching row: {}", session.dump("after /"));

    // The two rows the mark covers, read off the screen before the yank.
    let rows = session.screen_text();
    let reader = session.reader_rows(TRANSCRIPT_ROWS)[0];
    let want = [rows[reader].trim_end().to_string(), rows[reader + 1].trim_end().to_string()];

    session.send("vjy");
    let left = session.wait_until(Duration::from_secs(5), |screen| {
        !screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(left, "the yank did not return to the tail: {}", session.dump("after y"));
    assert_eq!(
        session.clipboard(),
        vec![want.join("\n")],
        "the clipboard does not hold the two marked rows: {}",
        session.dump("after y")
    );

    session.send("\x01]");
    let pasted = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        compose_row(&rows).is_some_and(|i| {
            rows[i].contains(want[0].trim()) && rows.get(i + 1).is_some_and(|l| l.contains(want[1].trim()))
        })
    });
    assert!(
        pasted,
        "the two yanked lines are not both in the draft: {}",
        session.dump("after Ctrl+A ]")
    );
}

/// Alternate scroll (DECSET 1007) goes on with the alternate screen and off on exit.
#[test]
fn alternate_scroll_is_taken_with_the_screen_and_given_back() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);
    assert_eq!(
        session.alternate_scroll(),
        (1, 0),
        "alternate scroll was not enabled after taking the screen: {}",
        session.dump("attached")
    );

    quit(&mut session);
    assert_eq!(
        session.alternate_scroll(),
        (1, 1),
        "alternate scroll was not disabled on the way out: {}",
        session.dump("after :q")
    );
}

/// Focus reporting (DECSET 1004) goes on/off with the screen; `ESC [ O` and `ESC [ I`
/// are handled as focus events rather than typed into the draft.
#[test]
fn focus_reporting_is_taken_with_the_screen_and_its_reports_are_not_keys() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);
    assert_eq!(
        session.focus_reporting(),
        (1, 0),
        "focus reporting was not enabled after taking the screen: {}",
        session.dump("attached")
    );

    // Insert mode, so a report mistaken for a key would be typed text.
    session.send("ihello");
    let typed = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, 80).any(|line| line.contains('❯') && line.contains("hello"))
    });
    assert!(typed, "{}", session.dump("after typing hello"));

    session.send("\x1b[O"); // focus out
    std::thread::sleep(Duration::from_millis(200));
    session.send("\x1b[I"); // focus in
    std::thread::sleep(Duration::from_millis(200));
    session.send("x");

    let still_typing = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, 80).any(|line| line.contains('❯') && line.contains("hellox"))
    });
    assert!(
        still_typing,
        "the draft did not take the next key after two focus reports: {}",
        session.dump("after focus reports")
    );
    let rows = session.screen_text();
    let draft = rows.iter().find(|l| l.contains('❯')).expect("a draft row").clone();
    assert!(
        !draft.contains("helloO") && !draft.contains("hellI") && !draft.contains("hellOx"),
        "a focus report landed in the draft: {draft:?}\n{}",
        session.dump("after focus reports")
    );

    quit(&mut session);
    assert_eq!(
        session.focus_reporting(),
        (1, 1),
        "focus reporting was not disabled on the way out: {}",
        session.dump("after :q")
    );
}

/// The window title names the current context (once per change) and restores
/// the shell's title on exit via xterm's title stack.
#[test]
fn the_window_title_follows_the_context_and_is_given_back() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    let titled = session.wait_until(Duration::from_secs(5), |_| {
        session.titles().last().is_some_and(|t| t == "probe — kaijutsu")
    });
    assert!(titled, "the title does not name the attached context: {:?}", session.titles());
    assert_eq!(
        session.title_stack(),
        (1, 0),
        "the shell's title was not pushed before the first title was set"
    );

    // A second context with a label of its own, then a switch to its seat.
    // The probe is a coder seat, which holds no `operator`; creating needs it.
    support::grant_operator(&_server, "probe");
    colon_line(&session, ":kj context create performer --name second");
    // Activity may reorder fluid digits between a frame and the next key.
    // This probe is about titles, so switch through a stable explicit pin.
    colon_line(&session, ":kj context promote second --slot 7");
    session.send("\x01\"");
    assert!(session.wait_until(Duration::from_secs(20), |s| {
        let rows: Vec<String> = s.rows(0, s.size().1).collect();
        is_pinned(&rows, "second") == Some(true) && picker_seat_digit(&rows, "second") == Some(7)
    }), "the title probe's context did not pin: {}", session.dump("pin second"));
    session.send("\x017");

    let switched = session.wait_until(Duration::from_secs(10), |_| {
        session.titles().last().is_some_and(|t| t == "second — kaijutsu")
    });
    assert!(
        switched,
        "the title does not name the context switched to: {:?}\n{}",
        session.titles(),
        session.dump("after the switch")
    );
    assert_eq!(
        session.titles(),
        vec!["probe — kaijutsu".to_string(), "second — kaijutsu".to_string()],
        "one title per change, and only on a change: {}",
        session.dump("after the switch")
    );

    quit(&mut session);
    assert_eq!(
        session.title_stack(),
        (1, 1),
        "the shell's own title was not restored on the way out"
    );
}

/// Type a `:` line and give the client a moment to run it. `Esc` goes on
/// its own, as [`quit`] explains, and it also takes down an ask card.
fn colon_line(session: &TuiSession, line: &str) {
    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send(&format!("{line}\r"));
    std::thread::sleep(Duration::from_millis(2000));
}

/// An ask notifies the desktop (OSC 777 + OSC 9) only while the terminal is unfocused.
#[test]
fn an_ask_notifies_the_desktop_only_while_unfocused() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    assert_eq!(session.notifications(), (0, 0), "nothing has been asked yet");

    // The focus report goes out *after* the line, and the pty delivers them
    // in order: typing is itself input, and input implies focus
    // (`App::saw_input`), so a focus-out sent first would be undone by the
    // very keys that raise the ask. The ledger push reaches the client as
    // soon as the ask exists, so the shell waits a second before raising
    // it: the ask lands after the focus-out whichever event the loop takes
    // first.
    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send(":!sleep 1; kj cc send foo hi\r");
    session.send("\x1b[O"); // focus out, before the ask lands
    let notified = session.wait_until(Duration::from_secs(15), |_| session.notifications() == (1, 1));
    assert!(
        notified,
        "an ask raised out of focus did not notify: {:?}\n{}",
        session.notifications(),
        session.dump("unfocused ask")
    );

    // The first card must be armed before `Esc` reaches it: a disarmed
    // card lets `Esc` through to the draft, and if it armed during the
    // line below, the `d` in `send` would deny its ask.
    let armed = session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "Esc aside"));
    assert!(armed, "the first ask's card never armed: {}", session.dump("first card"));
    // Nothing is sent to regain focus: typing the next line is what says
    // the player is here, which is the rule this half pins.
    colon_line(&session, ":kj cc send bar hi");
    // Wait until the card's hint line shows the poll round saw it as pending.
    let carded = session.wait_until(Duration::from_secs(20), |screen| {
        screen_contains_str(screen, "[v]iew ledger") && screen_contains_str(screen, "Esc aside")
    });
    assert!(carded, "the second ask never raised a card: {}", session.dump("focused ask"));
    // And a round more, so a notification this round would have made has
    // been made before the count below is read.
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(
        session.notifications(),
        (1, 1),
        "an ask raised in front of the player notified anyway: {}",
        session.dump("focused ask")
    );
}

// d. Resize keeps the band on screen and at the bottom

/// The band is the screen's last rows at any size: the status line is the
/// last row, the draft is above it, and neither is drawn twice.
#[test]
fn resize_keeps_the_band_at_the_bottom() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    for (rows, cols) in [(30u16, 100u16), (20u16, 60u16)] {
        session.resize(rows, cols);
        let settled = session.wait_until(Duration::from_secs(5), |screen| {
            let text: Vec<String> = screen.rows(0, cols).collect();
            text.len() == rows as usize
                && compose_row(&text) == Some(rows as usize - 2)
                && !text[rows as usize - 1].trim().is_empty()
        });
        let label = format!("after resize to {rows}x{cols}");
        assert!(settled, "never settled at {rows}x{cols}: {}", session.dump(&label));

        let text = session.screen_text();
        assert_eq!(
            text.iter().filter(|l| l.contains('\u{276f}')).count(),
            1,
            "the band must be on screen exactly once:\n{}",
            session.dump(&label)
        );
        for line in &text {
            assert!(line.chars().count() <= cols as usize, "row spilled past {cols} cols: {line:?}");
        }
    }
}

// d2. A resize re-wraps the transcript

/// Resizing re-wraps the transcript at the new width.
#[test]
fn a_resize_rewraps_the_transcript() {
    let _serial = serial();
    const MARKER: &str = "wrapme";
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // Twenty six-letter words, one line.
    let line = vec![MARKER; 20].join(" ");
    session.send(&format!(":!echo {line}\r"));
    let landed = session.wait_until(Duration::from_secs(20), |screen| {
        screen.rows(0, screen.size().1).filter(|l| l.contains(MARKER)).count() >= 2
    });
    assert!(landed, "the long result never landed: {}", session.dump("after :!echo"));
    let wide = session
        .screen_text()
        .iter()
        .filter(|l| l.contains(MARKER))
        .count();

    session.resize(24, 40);
    // Twenty words of six characters wrap five to a row at 40 columns: five
    // rows for the statement the shell echoed (its `$ echo` prefix takes
    // four words on the first row, then three full rows and a last word)
    // and four for the result's own body.
    const NARROW_ROWS: usize = 9;
    let rewrapped = session.wait_until(Duration::from_secs(10), |screen| {
        screen.size() == (24, 40)
            && screen.rows(0, 40).filter(|l| l.contains(MARKER)).count() == NARROW_ROWS
    });
    let narrow_rows: Vec<String> = session
        .screen_text()
        .into_iter()
        .filter(|l| l.contains(MARKER))
        .collect();
    assert!(
        rewrapped,
        "the transcript did not re-wrap to {NARROW_ROWS} rows at 40 columns (was {wide} rows, \
         now {narrow_rows:?}): {}",
        session.dump("after narrowing")
    );
    assert!(wide < NARROW_ROWS, "the 80-column wrap already took {wide} rows");
    for row in &narrow_rows {
        assert!(row.chars().count() <= 40, "a row spilled past 40 columns: {row:?}");
        assert!(
            row.trim_end().ends_with(MARKER),
            "the row broke mid-word, so the terminal wrapped it and the tui did not: {row:?}"
        );
    }
}

// e. Quit restores the terminal, quietly

/// `:q` restores the alternate screen without printing transcript text to the main screen.
#[test]
fn colon_q_is_quiet_on_the_main_screen() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // A block whose text only the tui's own screen ever held.
    session.send(":!echo quiet-exit-marker\r");
    let landed = session.wait_until(Duration::from_secs(20), |screen| {
        screen_contains_str(screen, "quiet-exit-marker")
    });
    assert!(landed, "{}", session.dump("before quit"));

    quit(&mut session);
    assert_terminal_restored(&session, "after :q");

    let (scrollback, visible) = session.history_snapshot();
    assert!(
        !scrollback.iter().chain(visible.iter()).any(|l| l.contains("quiet-exit-marker")),
        "the transcript was printed onto the main screen: {visible:?}"
    );
}

// g. A partial `:` line doesn't repeat into the transcript

#[test]
fn a_partial_colon_line_never_repeats_into_the_transcript() {
    let _serial = serial();
    const PARTIAL: &str = "zz partial";
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // A whole command lands blocks in the transcript; the partial line typed
    // right behind it reopens the bar while they arrive.
    session.send("\x1b:!kj context list\r");
    session.send(":zz partial");
    let landed = session.wait_until(Duration::from_secs(10), |screen| {
        let rows: Vec<String> = screen.rows(0, 80).collect();
        // The bar's own row: the `:` glyph, then the body without its prefix.
        rows.iter().any(|l| l.contains(":zz partial"))
    });
    assert!(landed, "{}", session.dump("after opening the bar with a partial line"));
    std::thread::sleep(Duration::from_millis(500));

    let text = session.screen_text();
    let bar_rows: Vec<&String> = text.iter().filter(|l| l.contains(PARTIAL)).collect();
    assert_eq!(
        bar_rows.len(),
        1,
        "the `:` bar must be on screen exactly once:\n{}",
        session.dump("after the command's blocks landed")
    );
}

// h. `:` opens a visible bar and doesn't leak into the draft

#[test]
fn colon_opens_a_visible_bar_and_only_a_real_edit_reaches_the_draft() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b"); // Esc: normal mode
    session.send(":");
    session.send("abc");
    let bar_visible = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains(":abc"))
    });
    assert!(bar_visible, "the `:` bar never became visible while typing: {}", session.dump("while typing :abc"));

    session.send("\x1b"); // Esc aborts the bar, discarding "abc"
    session.send("i");
    session.send("hello");
    let ok = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains("❯ hello"))
    });
    assert!(ok, "{}", session.dump("after typing hello"));

    let rows = session.screen_text();
    assert!(
        !rows.iter().any(|l| l.contains("abc")),
        "the aborted `:abc` reached the draft: {}",
        session.dump("after typing hello")
    );
}

// i. `:kj` and `:!` land real blocks

#[test]
fn colon_kj_runs_the_command_and_lands_its_output() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b:kj context list\r");
    let landed = session.wait_until(Duration::from_secs(10), |screen| {
        screen
            .rows(0, screen.size().1)
            .any(|l| l.contains("context") && l.contains("list"))
    });
    assert!(landed, "no block carrying the kj argv landed: {}", session.dump("after :kj context list"));
}

/// `:` opens the command bar even after a second `Esc` in normal mode.
#[test]
fn colon_kj_runs_after_a_second_esc() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b"); // Esc: normal mode
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| !screen_contains_str(screen, "INSERT")),
        "the INSERT banner never cleared: {}",
        session.dump("after Esc")
    );
    session.send("\x1b"); // Esc again: still normal mode
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "NORMAL")),
        "normal mode never showed: {}",
        session.dump("after Esc Esc")
    );

    session.send(":kj context list\r");
    let landed = session.wait_until(Duration::from_secs(10), |screen| {
        screen
            .rows(0, screen.size().1)
            .any(|l| l.contains("context") && l.contains("list"))
    });
    assert!(landed, "no block carrying the kj argv landed after Esc Esc: {}", session.dump("after Esc Esc"));
}

#[test]
fn colon_bang_runs_one_kaish_statement_and_lands_its_output() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b:!echo hi\r");
    // The result lands in the transcript, above the band — not on the
    // compose row, where the line was typed.
    let landed = session.wait_until(Duration::from_secs(10), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        let Some(draft) = compose_row(&rows) else { return false };
        rows[..draft].iter().any(|l| l.trim() == "hi")
    });
    assert!(landed, "{}", session.dump("after :!echo hi"));
}

// i2. Folds

fn transcript_row_is(screen: &vt100::Screen, line: &str) -> bool {
    screen.rows(0, screen.size().1).take(TRANSCRIPT_ROWS).any(|l| l.trim_end() == line)
}

/// A long result renders whole while newest, folds when followed, and `Ctrl+O` opens it in copy mode.
#[test]
fn a_long_result_folds_when_the_next_block_lands_and_ctrl_o_opens_it_in_place() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(150));
    session.send(":!seq 1 40 | sed 's/^/row-/'\r");
    let whole = session.wait_until(Duration::from_secs(20), |screen| transcript_row_is(screen, "row-40"));
    assert!(whole, "the newest result renders whole: {}", session.dump("after seq"));

    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(150));
    session.send(":!echo fold-marker\r");
    let folded = session.wait_until(Duration::from_secs(20), |screen| {
        transcript_holds(screen, "▸ 40 lines · row-40") && transcript_row_is(screen, "fold-marker")
    });
    assert!(folded, "the next block folds the long result: {}", session.dump("after echo"));
    assert!(
        !session.wait_until(Duration::from_millis(300), |screen| transcript_row_is(screen, "row-20")),
        "the folded body is off screen: {}",
        session.dump("folded")
    );

    // Copy mode, the reader onto the stub, then the toggle.
    session.send("\x01[");
    wait_for_scrolled(&session, "after Ctrl+A [");
    session.send("?40 lines\r");
    let on_stub = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        reader_rows(screen, TRANSCRIPT_ROWS).first().is_some_and(|&row| rows[row].contains("▸ 40 lines"))
    });
    assert!(on_stub, "the search put the reader on the stub: {}", session.dump("after ?"));

    session.send("\x0f");
    let opened = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        reader_rows(screen, TRANSCRIPT_ROWS).first().is_some_and(|&row| rows[row].trim_end() == "row-1")
            && transcript_row_is(screen, "row-2")
    });
    assert!(opened, "Ctrl+O opened the fold under the reader: {}", session.dump("after Ctrl+O"));
    let rows = session.screen_text();
    assert!(rows[23].contains("q leave"), "Ctrl+O did not snap to the tail: {}", session.dump("after Ctrl+O"));
}

// j. `:q` and `:q!` quit

#[test]
fn colon_q_exits_cleanly() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b:q\r");
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit: {}", session.dump("still running")));
    assert!(status.success(), "kaijutsu-tui exited with {status:?}: {}", session.dump("after :q"));
    assert_terminal_restored(&session, "after :q");
}

#[test]
fn colon_q_bang_exits_cleanly() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x1b:q!\r");
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit: {}", session.dump("still running")));
    assert!(status.success(), "kaijutsu-tui exited with {status:?}: {}", session.dump("after :q!"));
}

// k. `Ctrl+C` interrupts rather than quitting

#[test]
fn ctrl_c_can_interrupt_a_turn_without_a_start_event() {
    let _serial = serial();
    let (server, kernel) = EphemeralServer::start_with_kernel_handle();
    let key_dir = tempfile::tempdir().unwrap();
    let key = write_ephemeral_key(&server, key_dir.path());
    let session = TuiSession::spawn(server.addr, &key, 24, 100);
    wait_for_attach(&session);
    let context = support::live_context_ids(&server, "probe")[0];
    let kernel = kernel.blocking_recv().unwrap();
    // No TurnStarted reaches the client, just as when joining mid-turn.
    let lease = kernel.kernel.turns().begin(context);
    assert!(session.wait_until(CONNECT, |screen| screen_contains_str(screen, "turn active")),
        "{}", session.dump("after admission"));
    session.send("\x03");
    assert!(session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "interrupting")),
        "{}", session.dump("after Ctrl+C"));
    drop(lease);
    assert!(session.wait_until(CONNECT, |screen| !screen_contains_str(screen, "turn active")),
        "{}", session.dump("after release"));
}

#[test]
fn ctrl_c_alone_neither_interrupts_nor_quits() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x03");
    let noticed = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "nothing to interrupt")
    });
    assert!(noticed, "{}", session.dump("after one Ctrl+C"));
    assert!(session.wait_for_exit(Duration::from_millis(300)).is_none(), "a single Ctrl+C must not exit");
}

#[test]
fn ctrl_c_twice_within_the_window_still_does_not_exit() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("\x03\x03");
    // Nothing was running either time, so both presses post the same
    // "nothing to interrupt" notice rather than escalating — see
    // `interrupt::Ladder::press`.
    let noticed = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "nothing to interrupt")
    });
    assert!(noticed, "{}", session.dump("after two Ctrl+C"));
    assert!(
        session.wait_for_exit(Duration::from_millis(300)).is_none(),
        "Ctrl+C Ctrl+C must not exit — only `:q`/`:q!` quit"
    );
}

// e2. Every way out restores the terminal

/// What `run::restore_terminal` leaves behind, from the host shell's point
/// of view: the main screen buffer and a cooked line discipline. The cursor
/// shape reset rides the same sequence and `vt100` cannot observe it.
fn assert_terminal_restored(session: &TuiSession, label: &str) {
    assert!(!session.on_alternate_screen(), "still on the alternate screen {label}: {}", session.dump(label));
    #[cfg(unix)]
    assert_eq!(session.cooked(), Some(true), "raw mode left on {label}: {}", session.dump(label));
}

/// Scroll off the tail with `Ctrl+A [`, so an exit has the screen, raw mode
/// and a scrolled transcript to undo.
fn open_copy_mode(session: &TuiSession) {
    session.send("\x01[");
    let opened = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "q leave"));
    assert!(opened, "the transcript never left the tail: {}", session.dump("copy mode open"));
    assert!(session.on_alternate_screen(), "the session is not on the alternate screen: {}", session.dump("copy mode"));
}

/// `SIGTERM` — a runner's kill — ends the loop the way `:q` does, from the
/// alternate screen included.
#[cfg(unix)]
#[test]
fn sigterm_restores_the_terminal_from_the_alternate_screen() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);
    open_copy_mode(&session);

    let pid = session.pid().expect("pid available on unix");
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit on SIGTERM: {}", session.dump("still running")));
    assert!(status.success(), "a SIGTERM exit is a clean exit, got {status:?}: {}", session.dump("after SIGTERM"));
    assert_terminal_restored(&session, "after SIGTERM");
}

/// A panic unwinds past `leave_terminal`; the panic hook restores the
/// terminal before the message prints. `KAIJUTSU_TUI_PROBE_PANIC` makes
/// `F12` panic (`run.rs`, `Wires::probe_panic`).
#[cfg(unix)]
#[test]
fn a_panic_restores_the_terminal_from_the_alternate_screen() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_with_env(server.addr, &key_path, 24, 80, &[("KAIJUTSU_TUI_PROBE_PANIC", "1")]);
    wait_for_attach(&session);
    open_copy_mode(&session);

    session.send("\x1b[24~"); // F12
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit on the probe panic: {}", session.dump("still running")));
    assert!(!status.success(), "the probe panic must not look like a clean exit: {}", session.dump("after panic"));
    assert_terminal_restored(&session, "after the panic");
    // A panic inside a frame unwinds past the frame's own
    // `EndSynchronizedUpdate`; the restore path has to end it, or the
    // terminal paints nothing ever again (`run::restore_terminal`).
    assert_eq!(
        session.sync_updates_open(),
        0,
        "the terminal was left inside a synchronized update: {}",
        session.dump("after panic")
    );
    // `leave_terminal` and the panic hook both reach `restore_terminal`,
    // which is idempotent: the title stack is popped exactly as often as it
    // was pushed, never once more — a pop with no push behind it takes the
    // shell's own saved title off the stack (`run::pop_title`).
    let (pushes, pops) = session.title_stack();
    assert_eq!(pushes, pops, "the title stack is unbalanced after the panic: {pushes} pushed, {pops} popped");
    let (scrollback, visible) = session.history_snapshot();
    assert!(
        scrollback.iter().chain(visible.iter()).any(|l| l.contains("KAIJUTSU_TUI_PROBE_PANIC")),
        "the panic message is not on a readable screen: {}",
        session.dump("after panic")
    );
}

/// A panic *inside* a frame unwinds past that frame's
/// `EndSynchronizedUpdate`. The restore path ends the update itself, or the
/// terminal the player is handed back paints nothing at all
/// (`run::restore_terminal`). `KAIJUTSU_TUI_PROBE_PANIC=frame` makes `F12`
/// panic there rather than in the key path.
#[cfg(unix)]
#[test]
fn a_panic_inside_a_frame_ends_the_synchronized_update() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session =
        TuiSession::spawn_with_env(server.addr, &key_path, 24, 80, &[("KAIJUTSU_TUI_PROBE_PANIC", "frame")]);
    wait_for_attach(&session);

    session.send("\x1b[24~"); // F12
    let status = session.wait_for_exit(Duration::from_secs(5));
    assert!(status.is_some(), "process did not exit: {}", session.dump("still running"));
    assert_terminal_restored(&session, "after the frame panic");
    assert_eq!(
        session.sync_updates_open(),
        0,
        "the terminal was left inside a synchronized update: {}",
        session.dump("after the frame panic")
    );
}

#[test]
fn the_dashboard_reads_a_board_preview_quietly_and_opens_its_topic() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":kj board post . --title 'Plan review' 'Preview from a board post'\r");
    assert!(session.wait_until(Duration::from_secs(15), |s| screen_contains_str(s, "posted topic")),
        "the fixture post did not land: {}", session.dump("post"));
    let before = support::kernel_block_count(&server);
    session.send("\x01\"");
    assert!(session.wait_until(Duration::from_secs(10), |s| {
        screen_contains_str(s, "Boards ·") && screen_contains_str(s, "Plan review")
    }), "the dashboard never listed the topic: {}", session.dump("dashboard"));
    session.send("\t");
    assert!(session.wait_until(Duration::from_secs(10), |s| {
        screen_contains_str(s, "Topic 1/") && screen_contains_str(s, "Preview from a board post")
    }), "the topic preview did not land: {}", session.dump("preview"));
    session.send("\r");
    assert!(session.wait_until(Duration::from_secs(10), |s| {
        !screen_contains_str(s, "Roster ·") && screen_contains_str(s, "Plan review")
            && screen_contains_str(s, "Preview from a board post")
    }), "Enter did not open the topic in Boards: {}", session.dump("board topic"));
    assert_eq!(support::kernel_block_count(&server), before, "browsing authored a block");
}

// j2. The open picker follows a placement verb

/// `Some(true)` for an explicit pin, `Some(false)` for a fluid row.
fn is_pinned(rows: &[String], label: &str) -> Option<bool> {
    let row = picker_row_for(rows, label)?;
    let (marker, _) = picker_context_cells(&rows[row])?;
    Some(marker.ends_with('◆'))
}

/// Wait until the picker's cursor (`›`) is on `label`'s row. Typing a
/// filter puts it on the best label match, so a test that filters for a label
/// sends no movement key.
fn wait_for_cursor_on(session: &TuiSession, label: &str) {
    let landed = session.wait_until(Duration::from_secs(10), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_row_for(&rows, label).is_some_and(|i| rows[i].trim_start().starts_with('\u{203a}'))
    });
    assert!(landed, "the picker's cursor never reached {label}: {}", session.dump("cursor"));
}

/// `P` pins a fluid row at the requested digit and `d` releases it without closing the dashboard.
#[test]
fn a_placement_verb_moves_the_row_while_the_picker_stays_open() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":kj fork --name seatme\r");
    session.send("\x01\"");
    let listed = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_row_for(&rows, "seatme").is_some()
    });
    assert!(listed, "the fork never reached the open picker: {}", session.dump("picker"));

    // The parent's tail may also match. Wait for the exact label selection,
    // not for the parent to disappear from the results.
    session.send("/seatme\r");
    assert!(session.wait_until(Duration::from_secs(5), |s| screen_contains_str(s, "filter: seatme")),
        "the filter was not applied: {}", session.dump("filter"));
    wait_for_cursor_on(&session, "seatme");

    assert_eq!(is_pinned(&session.screen_text(), "seatme"), Some(false));
    session.send("P");
    assert!(session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "pin seatme to slot 0-9")
    }), "the pin prompt did not open: {}", session.dump("pin prompt"));
    session.send("7");
    let pinned = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        is_pinned(&rows, "seatme") == Some(true) && picker_seat_digit(&rows, "seatme") == Some(7)
    });
    assert!(pinned, "the row never pinned at slot 7: {}", session.dump("after pin"));

    wait_for_cursor_on(&session, "seatme");
    session.send("d");
    let unpinned = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        is_pinned(&rows, "seatme") == Some(false)
    });
    assert!(unpinned, "the pin stayed in the roster: {}", session.dump("after unpin"));
}

/// A placement key is a UI gesture: it runs quiet and authors no tool-call
/// pair in the row's transcript (`execute_kj_quiet`, not `execute_kj`).
#[test]
fn a_picker_placement_verb_authors_no_blocks() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":kj fork --name quietme\r");
    session.send("\x01\"");
    let listed = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_row_for(&rows, "quietme").is_some()
    });
    assert!(listed, "the fork never reached the open picker: {}", session.dump("picker"));
    session.send("/quietme\r");
    wait_for_cursor_on(&session, "quietme");

    let before = support::kernel_block_count(&server);
    assert_eq!(is_pinned(&session.screen_text(), "quietme"), Some(false));
    session.send("p");
    let moved = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        is_pinned(&rows, "quietme") == Some(true)
    });
    assert!(moved, "the row never pinned: {}", session.dump("after the verb"));
    assert_eq!(
        support::kernel_block_count(&server),
        before,
        "a picker placement key authored blocks: {}",
        session.dump("after the verb")
    );
}

/// `Ctrl+A q` demotes the context on screen with `kj context demote` and
/// lands on the previous context, whose draft comes back with it
/// (`docs/input.md`, "The prefix table").
#[test]
fn ctrl_a_q_demotes_the_context_and_goes_back() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":kj fork --name leaveme\r");
    session.send("izzhomezz\x1b");
    let typed = session.wait_until(Duration::from_secs(20), |screen| {
        screen.rows(0, screen.size().1).any(|l| l.contains('❯') && l.contains("zzhomezz"))
    });
    assert!(typed, "the draft never reached the compose row: {}", session.dump("typing"));

    session.send(":kj context switch leaveme\r");
    let away = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        compose_row(&rows).is_some_and(|i| !rows[i].contains("zzhomezz"))
    });
    assert!(away, "the switch to the fork never landed: {}", session.dump("switch"));

    session.send("\x01q");
    let back = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        compose_row(&rows).is_some_and(|i| rows[i].contains("zzhomezz"))
            // A visit does not promote, so the never-promoted fork demotes
            // (a promoted one would report "unpromoted").
            && rows.last().is_some_and(|l| l.contains("unpromoted") || l.contains("demoted"))
    });
    assert!(back, "Ctrl+A q did not demote and go back: {}", session.dump("after Ctrl+A q"));
}

/// `a` releases a drift ask card shown when entering the root console.
#[test]
fn a_drift_into_root_comes_up_as_an_ask_card_and_a_releases_it() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(30, 120);
    wait_for_attach(&session);

    drift_into_a_root_console(&server, "zzdriftbody");
    colon_line(&session, ":kj context switch console");
    let carded = session.wait_until(Duration::from_secs(20), |screen| {
        screen_contains_str(screen, "zzdriftbody") && screen_contains_str(screen, "Esc aside")
    });
    assert!(carded, "the held drift never came up as an ask card: {}", session.dump("drift card"));
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "push drift from")),
        "the card names where the drift came from: {}",
        session.dump("drift card")
    );
    assert!(
        !session.wait_until(Duration::from_secs(1), |screen| screen_contains_str(screen, "[A]llow always")),
        "a drift ask offers no standing rule: {}",
        session.dump("drift card")
    );

    session.send("iqq");
    std::thread::sleep(Duration::from_millis(500));
    let rows = session.screen_text();
    assert!(
        compose_row(&rows).is_some_and(|i| !rows[i].contains("qq")),
        "typing reached the draft under the card: {}",
        session.dump("held keys")
    );

    session.send("a");
    let released = session.wait_until(Duration::from_secs(20), |screen| !screen_contains_str(screen, "Esc aside"));
    assert!(released, "a did not answer the drift ask: {}", session.dump("after a"));
    colon_line(&session, ":kj ledger list --history");
    assert!(
        session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "allowed")),
        "the drift ask was not allowed: {}",
        session.dump("history")
    );
}

// m. A bracketed paste is text, not keystrokes

/// Two bracketed-pasted lines land in the draft as newlines without submitting.
#[test]
fn a_bracketed_paste_lands_in_the_draft_without_submitting() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    assert!(session.bracketed_paste(), "the client never turned bracketed paste on: {}", session.dump("attached"));

    session.send("\x1b[200~dd pasted one\rxp pasted two\x1b[201~");
    let landed = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        let first = rows.iter().position(|l| l.contains('❯') && l.contains("dd pasted one"));
        first.is_some_and(|i| rows.get(i + 1).is_some_and(|l| l.contains("xp pasted two")))
    });
    assert!(landed, "the paste did not land as two draft rows: {}", session.dump("after paste"));

    // Nothing was submitted: the draft is still there a moment later, and
    // the transcript above the band holds no user block carrying the first
    // line.
    std::thread::sleep(Duration::from_secs(2));
    let visible = session.screen_text();
    let draft = compose_row(&visible).expect("the draft is on screen");
    assert!(
        visible[draft].contains("dd pasted one"),
        "the draft was cleared, so something submitted: {}",
        session.dump("after paste")
    );
    assert!(
        !visible[..draft].iter().any(|l| l.contains("dd pasted one")),
        "the first pasted line was submitted as a turn: {}",
        session.dump("after paste")
    );

    // The `:` bar takes a paste flattened onto its one line.
    session.send(":kj ");
    session.send("\x1b[200~context\rlist\x1b[201~");
    let flat = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, ":kj context list"));
    assert!(flat, "the bar paste did not flatten onto the bar: {}", session.dump("bar paste"));
}

// m2. The client under test shares no state with the host

/// The client under test keeps its per-installation state beside its key,
/// not in the data directory of whoever runs the suite: the client id it
/// seeds there is the one a real client on the same host would read
/// (`crates/kaijutsu-tui/src/client_id.rs`).
#[test]
fn the_client_under_test_keeps_its_state_out_of_the_host_directories() {
    let _serial = serial();
    let (_server, key_dir, mut session) = spawn_session(24, 100);
    wait_for_attach(&session);
    let seeded = TuiSession::data_home(&key_dir.path().join("id_ed25519")).join("kaijutsu").join("tui-client-id");
    assert!(seeded.is_file(), "no client id was seeded at {}: {}", seeded.display(), session.dump("attached"));
    quit(&mut session);
}

// n. The client does not query cursor position

/// Full session sends zero `ESC [ 6 n` cursor queries and zero kitty keyboard queries.
#[test]
fn the_client_never_asks_where_the_cursor_is() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("ihello\x1b");
    let typed = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "hello")
    });
    assert!(typed, "the draft never showed: {}", session.dump("typing"));

    session.send("\x01\"");
    let opened = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "Roster ·"));
    assert!(opened, "picker never opened: {}", session.dump("picker"));
    session.send("\x1b");

    session.resize(30, 100);
    // The status line is the screen's last row once the client has redrawn
    // at the new size. Waiting on the parser's own size proves nothing: the
    // harness sets it the moment the pty resizes.
    let resized = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, 100).collect();
        rows.len() == 30 && !rows[29].trim().is_empty() && compose_row(&rows) == Some(28)
    });
    assert!(resized, "never redrew at the new size: {}", session.dump("resize"));

    // A full-screen surface and a suspend go through the same one terminal,
    // and neither anchors a frame to the cursor either.
    session.send("\x01[");
    let copy_mode = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "q leave"));
    assert!(copy_mode, "copy mode never opened: {}", session.dump("copy mode"));
    session.send("q");
    let back = session.wait_until(Duration::from_secs(5), |screen| !screen_contains_str(screen, "q leave"));
    assert!(back, "copy mode never closed: {}", session.dump("copy mode close"));

    #[cfg(unix)]
    {
        let pid = session.pid().expect("pid available on unix");
        session.send("\x1a"); // Ctrl+Z opens the kernel kaish REPL; a second press inside it suspends
        std::thread::sleep(Duration::from_millis(50));
        session.send("\x1a");
        std::thread::sleep(Duration::from_millis(300));
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
        }
        let alive = session.wait_until(Duration::from_secs(5), |screen| screen_contains(screen, '\u{276f}'));
        assert!(alive, "the client did not come back from the suspend: {}", session.dump("after SIGCONT"));
        // The suspend came back to the REPL; Ctrl+D returns to the conversation, where `quit` works.
        session.send("\x04");
        let left_repl = session.wait_until(Duration::from_secs(5), |screen| !screen_contains_str(screen, "[0]+  Stopped"));
        assert!(left_repl, "Ctrl+D did not leave the REPL after the suspend: {}", session.dump("after Ctrl+D"));
    }

    quit(&mut session);
    assert_eq!(
        session.cursor_queries(),
        0,
        "the client asked the terminal where the cursor is; a full-screen viewport never does"
    );
    assert_eq!(
        session.keyboard_queries(),
        0,
        "the client probed for the kitty keyboard protocol; it is requested with \
         --kitty-keyboard or not at all, never queried for (docs/input.md, \"Open\")"
    );
}

// l. `Ctrl+Z` suspends, one press, no toggle

/// `/proc/<pid>/stat`'s third field: `R` running, `S` sleeping, `T` stopped
/// (job-control), … (`man proc(5)`). The process's own name can carry
/// spaces or parens, so the state is read after the last `)` rather than by
/// splitting on whitespace from the front.
#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(')').next()?.trim_start().chars().next()
}

#[cfg(target_os = "linux")]
fn wait_for_proc_state(pid: u32, want: char, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if proc_state(pid) == Some(want) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `portable_pty::Child` has no stopped-state query, so we read `/proc` on Linux.
/// Self-directed `SIGTSTP` may be ignored by the test sandbox, so we poll `/proc`
/// best-effort and assert responsiveness after `SIGCONT`.
#[cfg(target_os = "linux")]
#[test]
fn ctrl_z_suspends_and_sigcont_resumes_a_responsive_client() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    let pid = session.pid().expect("pid available on Linux");

    // The second key can arrive while the first one's REPL attach is pending.
    session.send("\x1a\x1a");
    let stopped = wait_for_proc_state(pid, 'T', Duration::from_secs(2));
    if !stopped {
        eprintln!(
            "ctrl_z_suspends_and_sigcont_resumes_a_responsive_client: the stopped (T) state was \
             never observed (last seen: {:?}) — known sandbox limitation, see this test's doc \
             comment; continuing to the responsiveness assertion regardless.",
            proc_state(pid)
        );
    }

    // SIGCONT the way a shell's `fg` would — nothing plays that role here,
    // since the binary is the pty's direct child, not a job under a shell.
    // Harmless if the process was never actually stopped.
    unsafe {
        libc::kill(pid as i32, libc::SIGCONT);
    }

    assert!(session.wait_until(CONNECT, |screen| screen_contains_str(screen, "kaish")),
        "REPL did not attach on resume: {}", session.dump("after SIGCONT"));
    session.send("ix"); // `i`: a fresh draft rests in normal mode
    let responsive = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains('❯') && line.contains('x'))
    });
    assert!(responsive, "client did not respond after SIGCONT: {}", session.dump("after SIGCONT"));
    // The screen is taken again on the way back — vim's
    // `stoptermcap`/`starttermcap` order (`run::suspend`).
    assert!(
        session.on_alternate_screen(),
        "the client did not take the screen again after SIGCONT: {}",
        session.dump("after SIGCONT")
    );
    // Alternate scroll rides with the screen: on at attach, off before the
    // stop, on again on the way back.
    assert_eq!(
        session.alternate_scroll(),
        (2, 1),
        "alternate scroll did not follow the screen across the suspend: {}",
        session.dump("after SIGCONT")
    );
    // Focus reporting rides with it, the same three writes: a terminal left
    // reporting focus to a stopped job would send its reports into a pty
    // nobody is reading (`run::suspend`).
    assert_eq!(
        session.focus_reporting(),
        (2, 1),
        "focus reporting did not follow the screen across the suspend: {}",
        session.dump("after SIGCONT")
    );
    // The title stack balances across the suspend too: popped on the way
    // down, pushed again on the way back.
    assert_eq!(
        session.title_stack(),
        (2, 1),
        "the title stack did not follow the screen across the suspend: {}",
        session.dump("after SIGCONT")
    );
}

// l2. `Ctrl+Z` opens the kernel-hosted kaish REPL and `fg` returns to the TUI

/// Pressing `Ctrl+Z` opens the active context's persistent kernel kaish REPL
/// (creating no child context), starts in Insert mode, persists shell state
/// across `fg` and re-entry, and lets `jobs` / `fg` manage the suspended TUI.
#[test]
fn ctrl_z_opens_kernel_kaish_repl_and_fg_returns_to_conversation() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("tempdir for the ephemeral key");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_as_root(server.addr, &key_path, 24, 120);
    wait_for_attach(&session);

    let before_contexts = contexts_and_performers(&server).len();

    // Ctrl+Z opens the REPL immediately in Insert mode.
    session.send("\x1a");
    let opened = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "kaish") && screen_contains_str(screen, "│  INSERT")
    });
    assert!(opened, "Ctrl+Z did not open kaish REPL: {}", session.dump("after Ctrl+Z"));

    // No child context was created.
    assert_eq!(
        contexts_and_performers(&server).len(),
        before_contexts,
        "Ctrl+Z must not create a child context"
    );

    // Type immediately (Insert mode) and execute a shell variable assignment + echo.
    session.send("ANSWER=42\r");
    // The finished entry puts the command and its `✓` badge on one row. The
    // prompt ignores keys while a command runs, so the next line waits for it.
    let set_ok = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|l| l.contains("❯ ANSWER=42") && l.contains('✓'))
    });
    assert!(set_ok, "ASSIGN did not complete: {}", session.dump("after ANSWER=42"));

    session.send("echo \"repl-$ANSWER\"\r");
    let echoed = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "repl-42")
    });
    assert!(echoed, "echo did not print repl-42: {}", session.dump("after echo"));

    // `jobs` lists the suspended TUI as [0]+ Stopped.
    session.send("jobs\r");
    let jobs_ok = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "❯ jobs") && screen_contains_str(screen, "[0]+     Stopped")
    });
    assert!(jobs_ok, "jobs did not list kaijutsu-tui: {}", session.dump("after jobs"));

    // `fg` returns smoothly to the conversation.
    session.send("fg\r");
    let returned = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "[0]+  Stopped")
    });
    assert!(returned, "fg did not return to conversation: {}", session.dump("after fg"));

    // Re-entering with Ctrl+Z restores the same persistent REPL (history & $ANSWER kept).
    session.send("\x1a");
    let reopened = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "repl-42") && screen_contains_str(screen, "kaish")
    });
    assert!(reopened, "second Ctrl+Z did not restore REPL state: {}", session.dump("reopen"));

    // Ctrl+A <digit> switches seat while inside the REPL (parking the REPL on the kernel).
    let tester_seat = seat_of(&session, "tester");
    let mcp_seat = seat_of(&session, "mcp/tester");
    session.send(&format!("\x01{mcp_seat}"));
    let switched = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "[0]+  Stopped")
            && screen_contains_str(screen, "mcp/tester*")
            && screen_contains_str(screen, "↔ tester")
    });
    assert!(switched, "Ctrl+A {mcp_seat} did not switch seat from REPL: {}", session.dump("after seat switch"));

    // Switching back, Ctrl+Z re-opens the REPL, and Ctrl+D returns to conversation.
    session.send(&format!("\x01{tester_seat}"));
    let back_to_tester = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "tester*") && screen_contains_str(screen, "↔ mcp/tester")
    });
    assert!(back_to_tester, "Ctrl+A {tester_seat} did not return to tester: {}", session.dump("after return"));
    session.send("\x1a");
    let reopened2 = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "[0]+  Stopped")
    });
    assert!(reopened2, "Ctrl+Z did not reopen REPL after seat switch: {}", session.dump("reopen2"));
    session.send("\x04");
    let returned_eof = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "[0]+  Stopped")
    });
    assert!(returned_eof, "Ctrl+D did not return to conversation: {}", session.dump("after Ctrl+D"));

    quit(&mut session);
}

// j. A context switch takes the new context's draft with it

/// Context lines under the Roster heading carry a placement marker, then
/// optional current/activity/ask flags, then the label. Never match a label
/// mentioned in a preview, a board topic, or a transcript result.
fn picker_context_cells(row: &str) -> Option<(&str, &str)> {
    let mut cells = row.trim_start_matches(['›', ' ']).split_whitespace();
    let marker = cells.next()?;
    if marker != "·" && !marker.trim_end_matches('◆').chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let label = cells.find(|cell| !cell.chars().all(|c| matches!(c, '*' | '@' | '●' | '!')))?;
    Some((marker, label))
}

fn picker_row_for(rows: &[String], label: &str) -> Option<usize> {
    let start = picker_row(rows)? + 1;
    rows.iter().enumerate().skip(start).take_while(|(_, l)| !l.starts_with('─')).find_map(|(i, line)| {
        picker_context_cells(line).filter(|(_, cell)| *cell == label).map(|_| i)
    })
}

/// Switching through the picker loads the new context's draft via `switch_seat`,
/// matching `Ctrl+A <digit>`.
#[test]
fn switching_through_the_picker_loads_the_new_contexts_draft() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    // A second context to switch to.
    session.send(":kj fork --name altseat\r");
    // Type a draft into the context on screen: `i` opens insert on a draft
    // resting in normal mode.
    session.send("izzdraftzz\x1b");
    let typed = session.wait_until(Duration::from_secs(20), |screen| {
        screen.rows(0, screen.size().1).any(|l| l.contains('❯') && l.contains("zzdraftzz"))
    });
    assert!(typed, "the draft never reached the compose row: {}", session.dump("typing"));

    // An open picker rebuilds on every refresh round, so the fork appears
    // in it one round after it is made without closing and reopening.
    session.send("\x01\"");
    let listed = session.wait_until(Duration::from_secs(20), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_row_for(&rows, "altseat").is_some()
    });
    assert!(listed, "the fork never reached the picker: {}", session.dump("picker"));

    // The filter selects the exact context label even if a parent preview
    // also mentions it. Wait for apply so the next Enter switches context.
    session.send("/altseat\r");
    assert!(session.wait_until(Duration::from_secs(5), |s| screen_contains_str(s, "filter: altseat")),
        "the filter was not applied: {}", session.dump("filter"));
    wait_for_cursor_on(&session, "altseat");
    session.send("\r");

    let switched = session.wait_until(Duration::from_secs(10), |screen| {
        !screen_contains_str(screen, "Roster ·") && screen_contains(screen, '❯')
    });
    assert!(switched, "the picker never closed on the switch: {}", session.dump("switch"));

    let rows = session.screen_text();
    let compose = compose_row(&rows).expect("the compose row is drawn again after the switch");
    assert!(
        !rows[compose].contains("zzdraftzz"),
        "the previous context's draft is still on the compose line after switching to the fork:\n{}",
        session.dump("after switch")
    );
}

// n. Per-context transcripts and the hot set

/// Read the context's actual `Ctrl+A <digit>` address from its placement marker.
fn picker_seat_digit(rows: &[String], label: &str) -> Option<usize> {
    let row = picker_row_for(rows, label)?;
    let (marker, _) = picker_context_cells(&rows[row])?;
    marker.trim_end_matches('◆').parse().ok()
}

/// Clear any standing status-line notice via a shell statement (`run::handle_colon_line`).
fn clear_status_notice(session: &TuiSession) {
    session.send(":!echo seated\r");
}

/// Wait until the client has ranked `label` in the picker (`Ctrl+A "`), read
/// its `0..9` seat digit, and close the picker again with `Ctrl+A "` (which
/// toggles cleanly over both Conversation and the `Ctrl+Z` REPL without
/// changing the attached seat or window title).
fn seat_of(session: &TuiSession, label: &str) -> usize {
    session.send("\x01\"");
    let seated = session.wait_until(Duration::from_secs(25), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_seat_digit(&rows, label).is_some()
    });
    assert!(seated, "{label} never took a seat in the picker: {}", session.dump("seat"));
    let rows = session.screen_text();
    let digit = picker_seat_digit(&rows, label).expect("the seat was just seen");
    session.send("\x01\"");
    let closed = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "Roster ·") && screen_contains(screen, '\u{276f}')
    });
    assert!(closed, "picker did not close after reading seat: {}", session.dump("seat close"));
    digit
}

/// `Ctrl+A r` opens the `:` bar typed up to `kj context rotate `; `Enter`
/// rotates the seat on screen and the client follows the successor, which
/// shows as the predecessor's draft leaving the compose line
/// (`docs/input.md`, "The prefix table").
#[test]
fn ctrl_a_r_rotates_the_seat_and_follows_its_successor() {
    let _serial = serial();
    let (server, key_dir, session) = spawn_debug_session(24, 100);
    wait_for_attach(&session);
    let before = support::live_context_ids(&server, "probe");
    assert_eq!(before.len(), 1);

    session.send("ipredecessor-draft\x1b");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "predecessor-draft")),
        "the draft never drew: {}",
        session.dump("draft")
    );
    session.send("\x01r");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, ":kj context rotate")),
        "the bar was not prefilled: {}",
        session.dump("after Ctrl+A r")
    );
    session.send("\r");
    let followed = session.wait_until(Duration::from_secs(20), |screen| {
        // The successor's transcript excerpt may quote the draft; its input
        // line must not hold it.
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        screen_contains_str(screen, "Rotated probe")
            && compose_row(&rows).is_some_and(|row| !rows[row].contains("predecessor-draft"))
    });
    assert!(followed, "the client did not follow the successor: {}", session.dump("after rotate"));
    let after = support::live_context_ids(&server, "probe");
    assert_eq!(after.len(), 1);
    assert_ne!(before, after);
    let log = TuiSession::log_path(&key_dir.path().join("id_ed25519"));
    let watching = format!("watching context feed context={}", after[0].short());
    assert!(session.wait_until(Duration::from_secs(10), |_| {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains(&watching))
    }), "the client did not watch the successor: {}", session.dump("after rotate"));
}

/// `Ctrl+A '` prefills `kj context switch `; the structured run is pinned,
/// so the client follows the target the result names.
#[test]
fn ctrl_a_quote_switches_by_prompt() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    fork_and_seat(&session, "elsewhere");
    session.send("ihome-draft\x1b");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "home-draft")),
        "the draft never drew: {}",
        session.dump("draft")
    );
    session.send("\x01'");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, ":kj context switch")),
        "the bar was not prefilled: {}",
        session.dump("after Ctrl+A '")
    );
    session.send("elsewhere\r");
    let followed = session.wait_until(Duration::from_secs(20), |screen| {
        screen_contains_str(screen, "switched to") && !screen_contains_str(screen, "home-draft")
    });
    assert!(followed, "the client did not follow the switch: {}", session.dump("after switch"));
}

/// The draft on screen names the seat: each seat here carries its own, so a
/// switch shows as one draft leaving and the other arriving.
fn seat_with_two_drafts(session: &TuiSession) -> usize {
    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    fork_and_seat(session, "elsewhere");
    let seat = settled_seat(session, "elsewhere");
    session.send("ihome-draft\x1b");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "home-draft")),
        "the draft never drew: {}",
        session.dump("draft")
    );
    // `Esc` on its own, so the next byte is not read as `Alt+<byte>`.
    std::thread::sleep(Duration::from_millis(200));
    seat
}

fn assert_left_home(session: &TuiSession, what: &str) {
    let left = session.wait_until(Duration::from_secs(15), |screen| {
        !screen_contains_str(screen, "home-draft") && screen_contains(screen, '\u{276f}')
    });
    assert!(left, "{what}: {}", session.dump(what));
}

#[test]
fn the_picker_and_prefix_both_reach_a_sparse_pin() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    seat_with_two_drafts(&session);
    session.send(":kj context promote elsewhere --slot 7\r");
    session.send("\x01\"");
    let pinned = session.wait_until(Duration::from_secs(25), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        picker_seat_digit(&rows, "elsewhere") == Some(7)
    });
    assert!(pinned, "the picker did not show digit 7: {}", session.dump("pin"));
    session.send("\x017");
    assert_left_home(&session, "Ctrl+A 7 did not switch to the pinned context");
}

/// `Ctrl+A <digit>` from compose's normal mode, mid-draft: the prefix is
/// never the draft's key, whatever vi mode the draft is in.
#[test]
fn the_prefix_switches_seats_from_normal_mode_mid_draft() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    let seat = seat_with_two_drafts(&session);

    session.send("\x01");
    assert!(
        session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "Ctrl+A:")),
        "the prefix never armed from normal mode: {}",
        session.dump("armed")
    );
    session.send(&format!("{seat}"));
    assert_left_home(&session, "the chord did not switch from normal mode");
}

/// The prefix pops over the open picker: `Ctrl+A` is never the picker's `a`
/// (archive), and `Ctrl+A <digit>` takes the picker down and switches.
#[test]
fn the_prefix_pops_over_the_open_picker() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    let seat = seat_with_two_drafts(&session);

    session.send("\x01\"");
    assert!(
        session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "Roster ·")),
        "the picker never opened: {}",
        session.dump("picker")
    );
    session.send("\x01");
    std::thread::sleep(Duration::from_millis(300));
    session.send(&format!("{seat}"));
    assert_left_home(&session, "the chord did not switch over the picker");
    let rows = session.screen_text().join("\n");
    assert!(!rows.contains("Roster ·"), "the picker stayed up: {}", session.dump("picker"));
    assert!(!rows.contains("archive"), "a chord reached the picker as a verb: {}", session.dump("picker"));
}

/// Keys typed into the full-screen editor faster than the kernel answers
/// land in order, backspaces and pastes included.
#[test]
fn a_burst_into_the_editor_lands_in_order_with_a_paste_in_place() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":!vi /config/rc/lib/create/S16-handoff.kai\r");
    let in_editor = |screen: &vt100::Screen| screen_contains_str(screen, "S16-handoff.kai") && !screen_contains(screen, '\u{276f}');
    assert!(session.wait_until(Duration::from_secs(15), in_editor), "vi never opened: {}", session.dump("vi"));

    // The status line names the file before the kernel has answered with its
    // text; keys sent in that gap have no buffer to land in.
    assert!(
        session.wait_until(Duration::from_secs(15), |screen| screen_contains_str(screen, "inject a character")),
        "the editor never drew the file: {}",
        session.dump("vi loaded")
    );
    session.send("ggOone two\x7f\x7f\x7fthree");
    session.send("\x1b[200~PASTED\x1b[201~");
    session.send("four");
    let typed = session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "one threePASTEDfour"));
    assert!(typed, "the editor did not land the burst in order: {}", session.dump("burst"));

    // Leave without writing: `Esc` on its own, then `:q!`.
    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send(":q!\r");
    let back = session.wait_until(Duration::from_secs(10), |screen| screen_contains(screen, '\u{276f}'));
    assert!(back, "the editor did not close: {}", session.dump("quit"));
}

/// `y` in kernel vi copies to the terminal clipboard over OSC 52 once per yank;
/// motions and deletes write nothing.
#[test]
fn a_yank_in_a_kernel_vi_session_is_copied_over_osc52() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    assert!(session.clipboard().is_empty(), "nothing has been yanked yet");

    session.send(":!vi /config/rc/lib/create/S16-handoff.kai\r");
    let in_editor = |screen: &vt100::Screen| screen_contains_str(screen, "S16-handoff.kai") && !screen_contains(screen, '\u{276f}');
    assert!(session.wait_until(Duration::from_secs(15), in_editor), "vi never opened: {}", session.dump("vi"));
    assert!(
        session.wait_until(Duration::from_secs(15), |screen| screen_contains_str(screen, "inject a character")),
        "the editor never drew the file: {}",
        session.dump("vi loaded")
    );

    session.send("ggyy");
    let copied = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if !session.clipboard().is_empty() || std::time::Instant::now() > deadline {
                break session.clipboard();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    assert_eq!(copied.len(), 1, "yy writes the clipboard once: {}", session.dump("after yy"));
    assert!(copied[0].ends_with('\n'), "a line yank ends in a newline: {:?}", copied[0]);

    // A motion and a delete yank nothing. The screen settling on the deleted
    // line's absence proves the kernel answered both before the check.
    let first = copied[0].trim_end().to_string();
    session.send("jdd");
    session.send("gg");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(session.clipboard(), copied, "a motion and a delete wrote the clipboard: {}", session.dump("after dd"));

    session.send("\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send(":q!\r");
    let back = session.wait_until(Duration::from_secs(10), |screen| screen_contains(screen, '\u{276f}'));
    assert!(back, "the editor did not close ({first}): {}", session.dump("quit"));
}

/// The prefix pops over the full-screen editor, leaving it parked in its context
/// until `Ctrl+A Ctrl+A` restores it.
#[test]
fn the_prefix_leaves_the_editor_parked_and_the_way_back_restores_it() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    let seat = seat_with_two_drafts(&session);

    session.send(":!vi /config/rc/lib/create/S10-binding.kai\r");
    let in_editor = |screen: &vt100::Screen| screen_contains_str(screen, "S10-binding.kai") && !screen_contains(screen, '\u{276f}');
    assert!(session.wait_until(Duration::from_secs(15), in_editor), "vi never opened: {}", session.dump("vi"));

    session.send("\x01");
    std::thread::sleep(Duration::from_millis(300));
    session.send(&format!("{seat}"));
    let away = session.wait_until(Duration::from_secs(15), |screen| {
        screen_contains(screen, '\u{276f}') && !screen_contains_str(screen, "home-draft")
    });
    assert!(away, "the chord did not leave the editor: {}", session.dump("away"));

    session.send("\x01");
    std::thread::sleep(Duration::from_millis(300));
    session.send("\x01");
    assert!(
        session.wait_until(Duration::from_secs(15), in_editor),
        "coming back did not restore the editor: {}",
        session.dump("back")
    );
}

/// The prefix pops over the open ledger the same way.
#[test]
fn the_prefix_pops_over_the_open_ledger() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);
    let seat = seat_with_two_drafts(&session);

    session.send("\x01l");
    std::thread::sleep(Duration::from_millis(1500));
    session.send("\x01");
    std::thread::sleep(Duration::from_millis(300));
    session.send(&format!("{seat}"));
    assert_left_home(&session, "the chord did not switch over the ledger");
}

/// Fork a context named `label` and wait until the status line seats it —
/// the proof that the kernel made it and this client has ranked it, before
/// a chord addresses it by seat.
fn fork_and_seat(session: &TuiSession, label: &str) -> usize {
    session.send(&format!(":kj fork --name {label}\r"));
    clear_status_notice(session);
    seat_of(session, label)
}

/// [`seat_of`] once the rank has settled: when the context on screen, where the
/// notice command just ran, is back at digit 0. The kernel stamps a context's
/// activity at most once a second, so a notice run right after other activity
/// can go uncounted and leave the fork first. Each retry runs it again.
fn settled_seat(session: &TuiSession, label: &str) -> usize {
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    loop {
        session.send("\x01\"");
        let settled = session.wait_until(Duration::from_secs(8), |screen| {
            let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
            picker_seat_digit(&rows, label).is_some() && rows.iter().any(|row| row.contains(" 0 * "))
        });
        let ranked = session.dump("picker");
        session.send("\x01\"");
        let closed = session.wait_until(Duration::from_secs(5), |screen| {
            !screen_contains_str(screen, "Roster ·") && screen_contains(screen, '\u{276f}')
        });
        assert!(closed, "picker did not close: {}", session.dump("settle close"));
        if settled {
            return seat_of(session, label);
        }
        assert!(std::time::Instant::now() < deadline, "the rank never settled: {ranked}");
        clear_status_notice(session);
    }
}

/// One refresh period and then some (`run::REFRESH` is 5 s): long enough
/// that a round that would have hydrated something has run.
const REFRESH_DWELL: Duration = Duration::from_secs(7);

/// Assert the roster reflects the explicit pin used in the residency probe.
fn assert_pin(session: &TuiSession, label: &str, pinned: bool) {
    session.send("\x01\"");
    let landed = session.wait_until(Duration::from_secs(25), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        is_pinned(&rows, label) == Some(pinned)
    });
    assert!(
        landed,
        "{label} does not have pinned={pinned}: {}",
        session.dump("pin")
    );
    session.send("\x1b");
    let dismissed = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "Roster ·") && screen_contains(screen, '\u{276f}')
    });
    assert!(dismissed, "the picker never closed: {}", session.dump("band"));
}

/// Switch to seat `digit` and wait for the band to be drawn again.
fn switch_to_seat(session: &TuiSession, digit: usize) {
    session.send(&format!("\x01{digit}"));
    let drawn = session.wait_until(Duration::from_secs(10), |screen| screen_contains(screen, '\u{276f}'));
    assert!(drawn, "the switch to seat {digit} drew nothing: {}", session.dump("switch"));
}

/// A context keeps its own scroll offset across `Ctrl+A` switches; a newly
/// visited context opens at its live tail.
#[test]
fn a_scrolled_context_comes_back_scrolled_after_a_switch() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);
    fill_transcript(&session);
    fork_and_seat(&session, "altplace");
    let other = settled_seat(&session, "altplace");

    wheel_up(&session);
    wait_for_scrolled(&session, "after three Up");
    let place = settled_readout(&session);

    switch_to_seat(&session, other);
    // A line only the fork has, so "the fork is on screen" is something the
    // screen can be asked — a blank transcript area is not at its tail, it
    // is not drawn at all.
    session.send(":!echo in-fork\r");
    // In the transcript area, not anywhere on screen: the `:` bar carries
    // the same words while the line is being typed.
    let landed = session.wait_until(Duration::from_secs(20), |screen| {
        transcript_holds(screen, "in-fork")
    });
    assert!(landed, "the fork's own transcript never drew: {}", session.dump("altplace"));
    let at_tail = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "q leave")
    });
    assert!(at_tail, "the fork did not open on its own live tail: {}", session.dump("altplace"));

    session.send("\x01\x01");
    let back = session.wait_until(Duration::from_secs(10), |screen| {
        screen.rows(0, screen.size().1).any(|l| l.contains("q leave"))
    });
    assert!(back, "the scrolled context did not come back scrolled: {}", session.dump("back"));
    assert_eq!(
        readout(&session),
        Some(place),
        "the reader landed somewhere else: {}",
        session.dump("back")
    );

    // And the fork is still at its tail on return, not carrying the other
    // context's place.
    switch_to_seat(&session, other);
    let still_tail = session.wait_until(Duration::from_secs(5), |screen| {
        !screen_contains_str(screen, "q leave") && transcript_holds(screen, "in-fork")
    });
    assert!(
        still_tail,
        "the fork came back scrolled, or without its own transcript: {}",
        session.dump("altplace again")
    );
}

/// One line per context made resident (`run::watch_context`'s
/// `tracing::debug!`). Counting them tells a hydrate from a redraw, which
/// nothing on screen can.
const WATCH_LINE: &str = "watching context feed";

fn watches(log: &std::path::Path) -> usize {
    std::fs::read_to_string(log).map(|text| text.matches(WATCH_LINE).count()).unwrap_or(0)
}

/// Poll the log until it holds `want` watch lines, and return what it holds
/// then — `want` on success, fewer on a timeout, so the assertion can say
/// what it actually found.
fn wait_for_watches(log: &std::path::Path, want: usize, timeout: Duration) -> usize {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let seen = watches(log);
        if seen >= want || std::time::Instant::now() >= deadline {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A context explicitly pinned goes resident on the next refresh round
/// without needing a switch; log lines verify hydrate vs. redraw.
#[test]
fn a_promoted_context_goes_resident_before_any_switch_to_it() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("tempdir for the ephemeral key");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let session = TuiSession::spawn_with_env(
        server.addr,
        &key_path,
        24,
        80,
        &[("RUST_LOG", "warn,kaijutsu_tui=debug")],
    );
    let log = TuiSession::log_path(&key_path);
    wait_for_attach(&session);

    assert_eq!(
        wait_for_watches(&log, 1, CONNECT),
        1,
        "the context on screen is the session's first resident"
    );

    fork_and_seat(&session, "hotseat");
    // A fork starts fluid, in the recent band, which is
    // outside the hot set. Read it, then dwell a whole refresh period so a
    // round that would have hydrated it has had its chance.
    assert_pin(&session, "hotseat", false);
    std::thread::sleep(REFRESH_DWELL);
    assert_eq!(
        watches(&log),
        1,
        "a context outside the ring was hydrated:\n{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );

    session.send(":kj context promote hotseat\r");
    assert_pin(&session, "hotseat", true);
    // Two refresh rounds: the rank the hot set reads is recomputed on the
    // 5 s timer, and a cold run can spend one of them building.
    assert_eq!(
        wait_for_watches(&log, 2, Duration::from_secs(25)),
        2,
        "the promoted context never went resident on its own:\n{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );

    // A promote moves the seats, so the digit is read again — and the
    // status row carries the promote's notice until a shell line clears it.
    clear_status_notice(&session);
    let hot = seat_of(&session, "hotseat");
    switch_to_seat(&session, hot);
    session.send("\x01\x01");
    switch_to_seat(&session, hot);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        watches(&log),
        2,
        "a resident context was hydrated again on a switch:\n{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
}

// o. Chords don't lock the keyboard (`Ctrl+A a`)

/// `Ctrl+A` followed by any key hands control back to compose (including `Ctrl+A a`
/// and unbound keys).
#[test]
fn a_chord_never_locks_the_keyboard() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    // An unbound chord names the key on the status line
    // (`run::act`'s `Intent::Unbound` arm) rather than swallowing it.
    session.send("\x01x");
    let named = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, screen.size().1).collect();
        rows.last().is_some_and(|row| row.contains("Ctrl+A x is not bound"))
    });
    assert!(named, "the unbound chord never named the key: {}", session.dump("unbound chord"));

    // And the very next keystroke still reaches the draft — `\x1b` forces
    // normal mode first so entering insert with `i` is unambiguous whatever
    // mode the unbound chord left compose in.
    session.send("\x1bimarker-one");
    let landed_one = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, 80).collect();
        compose_row(&rows).is_some_and(|row| rows[row].contains("marker-one"))
    });
    assert!(landed_one, "typing after an unbound chord never reached the draft: {}", session.dump("after unbound"));

    // `Ctrl+A a`: screen's own `C-a a`, a literal `Ctrl+A` sent to the draft
    // (`keys::Keys::interpret`, the bare-`a` arm). What the vi engine does
    // with the byte is its own business; what this probe pins is that the
    // keyboard is not left armed or stuck afterward.
    session.send("\x01a");
    session.send("\x1bimarker-two");
    let landed_two = session.wait_until(Duration::from_secs(5), |screen| {
        let rows: Vec<String> = screen.rows(0, 80).collect();
        compose_row(&rows).is_some_and(|row| rows[row].contains("marker-two"))
    });
    assert!(
        landed_two,
        "typing after Ctrl+A a never reached the draft — the chord locked the keyboard: {}",
        session.dump("after ctrl+a a")
    );
}

// e2. Task panics exit cleanly via the main loop instead of restoring under a live loop

/// `KAIJUTSU_TUI_PROBE_PANIC=task` makes `F12` `spawn_local` a task that
/// panics — the shape of `Feeds::pump`'s forwarder or a hydrate round, whose
/// `JoinHandle` the loop never joins. Unlike the on-key and in-frame probes,
/// this panic does not unwind `event_loop` itself, so the hook must not
/// restore the terminal in place (`run::panic_unwinds_the_loop`); instead it
/// records the panic and the loop notices it on its next iteration
/// (`run::TASK_PANIC`) and ends normally through `leave_terminal`, the same
/// path `:q` takes.
#[cfg(unix)]
#[test]
fn a_panic_inside_a_task_ends_the_client_and_restores_the_terminal() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_with_env(server.addr, &key_path, 24, 80, &[("KAIJUTSU_TUI_PROBE_PANIC", "task")]);
    wait_for_attach(&session);
    open_copy_mode(&session);

    session.send("\x1b[24~"); // F12
    let status = session.wait_for_exit(Duration::from_secs(5));
    let status = status.unwrap_or_else(|| panic!("process did not exit on the task panic: {}", session.dump("still running")));
    assert!(!status.success(), "a task panic must not look like a clean exit: {}", session.dump("after the task panic"));
    assert_terminal_restored(&session, "after the task panic");
    assert_eq!(
        session.sync_updates_open(),
        0,
        "the terminal was left inside a synchronized update: {}",
        session.dump("after the task panic")
    );
    let (pushes, pops) = session.title_stack();
    assert_eq!(pushes, pops, "the title stack is unbalanced after the task panic: {pushes} pushed, {pops} popped");
    let (scrollback, visible) = session.history_snapshot();
    assert!(
        scrollback.iter().chain(visible.iter()).any(|l| l.contains("KAIJUTSU_TUI_PROBE_PANIC")),
        "the panic message is not on a readable screen: {}",
        session.dump("after the task panic")
    );
}

// p. Kitty keyboard protocol: on by `--kitty-keyboard`, not queried

/// Without `--kitty-keyboard`, neither enhancement flags nor `CSI ? u` queries are sent.
#[test]
fn the_kitty_keyboard_is_off_unless_asked() {
    let _serial = serial();
    let (_server, _key_dir, mut session) = spawn_session(24, 80);
    wait_for_attach(&session);
    quit(&mut session);

    assert_eq!(
        session.keyboard_enhancement(),
        (0, 0),
        "the kitty keyboard protocol was pushed without --kitty-keyboard: {}",
        session.dump("after quit")
    );
    assert_eq!(
        session.keyboard_queries(),
        0,
        "the client queried for kitty keyboard support instead of just requesting it: {}",
        session.dump("after quit")
    );
}

/// `--kitty-keyboard` pushes one keyboard-enhancement flag stack frame with
/// the alternate screen and pops it on the way out — kitty keeps a separate
/// flag stack per screen buffer, so the push lands after `?1049h` and the
/// pop before `?1049l` (`run::enter_terminal`, `run::restore_terminal`). The
/// stack follows the screen across a suspend too, the same shape as the
/// title stack and focus reporting (`run::suspend`): popped on the way
/// down, pushed again on the way back.
#[cfg(unix)]
#[test]
fn the_kitty_keyboard_is_taken_with_the_screen_and_given_back() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_with_args(server.addr, &key_path, 24, 80, &["--kitty-keyboard"]);
    wait_for_attach(&session);
    assert_eq!(
        session.keyboard_enhancement(),
        (1, 0),
        "the kitty keyboard protocol was not pushed with the screen: {}",
        session.dump("after attach")
    );
    assert_eq!(
        session.keyboard_off_screen(),
        0,
        "the push landed before ?1049h, on the primary screen's flag stack: {}",
        session.dump("after attach")
    );

    let pid = session.pid().expect("pid available on unix");
    session.send("\x1a"); // Ctrl+Z opens the kernel kaish REPL; a second press inside it suspends
    std::thread::sleep(Duration::from_millis(50));
    session.send("\x1a");
    std::thread::sleep(Duration::from_millis(300));
    // SIGCONT the way a shell's `fg` would; harmless if the process was
    // never actually stopped (`ctrl_z_suspends_and_sigcont_resumes_a_
    // responsive_client`'s sandbox note applies here too).
    unsafe {
        libc::kill(pid as i32, libc::SIGCONT);
    }
    // The suspend came back to the REPL; Ctrl+D returns to the conversation.
    session.send("\x04");
    let left_repl = session.wait_until(Duration::from_secs(5), |screen| !screen_contains_str(screen, "[0]+  Stopped"));
    assert!(left_repl, "Ctrl+D did not leave the REPL after the suspend: {}", session.dump("after Ctrl+D"));
    session.send("ix");
    let responsive = session.wait_until(Duration::from_secs(5), |screen| {
        screen.rows(0, screen.size().1).any(|line| line.contains('❯') && line.contains('x'))
    });
    assert!(responsive, "client did not respond after SIGCONT: {}", session.dump("after SIGCONT"));
    assert_eq!(
        session.keyboard_enhancement(),
        (2, 1),
        "the keyboard-enhancement flag stack did not follow the screen across the suspend: {}",
        session.dump("after SIGCONT")
    );
    assert_eq!(
        session.keyboard_off_screen(),
        0,
        "a push or pop around the suspend landed outside the alternate screen: {}",
        session.dump("after SIGCONT")
    );

    quit(&mut session);
    assert_eq!(
        session.keyboard_enhancement(),
        (2, 2),
        "the keyboard-enhancement flag stack is unbalanced after :q: {}",
        session.dump("after quit")
    );
    assert_eq!(
        session.keyboard_off_screen(),
        0,
        "the pop landed after ?1049l, on the primary screen's flag stack: {}",
        session.dump("after quit")
    );
}

/// `Shift+Enter` (`CSI 13;2u`) is reserved under kitty keyboard and does not submit.
#[test]
fn shift_enter_is_reserved_under_the_kitty_protocol() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_with_args(server.addr, &key_path, 24, 80, &["--kitty-keyboard"]);
    wait_for_attach(&session);

    session.send("ishift enter reserved");
    let typed = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "│  INSERT") && screen_contains_str(screen, "shift enter reserved")
    });
    assert!(typed, "never entered insert mode with the draft typed: {}", session.dump("insert"));

    session.send("\x1b[13;2u"); // the kitty-encoded Shift+Enter
    std::thread::sleep(Duration::from_secs(2));
    let rows = session.screen_text();
    let draft = compose_row(&rows).expect("the draft is on screen");
    assert!(
        rows[draft].contains("shift enter reserved"),
        "the draft was cleared, so Shift+Enter submitted: {}",
        session.dump("after Shift+Enter")
    );
    assert!(
        !rows[draft..].iter().any(|l| l.contains("submit failed")),
        "Shift+Enter tried to submit: {}",
        session.dump("after Shift+Enter")
    );

    quit(&mut session);
}

/// Kitty-encoded `Esc` (`CSI 27 u`) leaves insert mode unambiguously.
#[test]
fn a_lone_escape_leaves_insert_mode_under_the_kitty_protocol() {
    let _serial = serial();
    let server = EphemeralServer::start();
    let key_dir = tempfile::tempdir().expect("key tempdir");
    let key_path = write_ephemeral_key(&server, key_dir.path());
    let mut session = TuiSession::spawn_with_args(server.addr, &key_path, 24, 80, &["--kitty-keyboard"]);
    wait_for_attach(&session);

    session.send("ihello");
    let inserted = session.wait_until(Duration::from_secs(5), |screen| {
        screen_contains_str(screen, "│  INSERT") && screen_contains_str(screen, "hello")
    });
    assert!(inserted, "never entered insert mode with the draft typed: {}", session.dump("insert"));

    session.send("\x1b[27u"); // the kitty-encoded lone Esc
    let normal = session.wait_until(Duration::from_secs(5), |screen| screen_contains_str(screen, "│  NORMAL"));
    assert!(normal, "the kitty-encoded lone Esc never left insert mode: {}", session.dump("after kitty Esc"));

    quit(&mut session);
}




// Registers: yy/dd/p across clients

/// What the kernel holds in the unnamed register for the root principal,
/// polled for up to `timeout` until `want` is true of it.
fn wait_for_kernel_register(server: &EphemeralServer, timeout: Duration, want: impl Fn(&str) -> bool) -> Option<String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let held = support::kernel_registers(server).into_iter().find(|(name, _)| *name == '"').map(|(_, text)| text);
        if let Some(text) = held.filter(|text| want(text)) {
            return Some(text);
        }
        if std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `dd` and `yy` on the compose line reach the kernel's registers, where a
/// `p` in another client or a kernel vi session finds them.
#[test]
fn a_dd_and_a_yy_in_compose_reach_the_kernels_registers() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("ihello world\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send("dd");
    let held = wait_for_kernel_register(&server, Duration::from_secs(10), |text| text == "hello world\n");
    assert_eq!(held.as_deref(), Some("hello world\n"), "the kernel never held the deleted line: {}", session.dump("after dd"));

    session.send("ione\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send("yy");
    let held = wait_for_kernel_register(&server, Duration::from_secs(10), |text| text == "one\n");
    assert_eq!(held.as_deref(), Some("one\n"), "the kernel never held the yanked line: {}", session.dump("after yy"));
    assert_eq!(session.clipboard(), vec!["one\n".to_string()], "only the yank reaches the clipboard");
}

/// A write another connection of the player makes is applied to compose's
/// registers: `p` puts it, and it is not written to the clipboard.
#[test]
fn a_write_from_another_client_is_put_by_p_in_compose() {
    use kaijutsu_types::editor::{RegisterShape, RegisterWrite, RegisterWriteKind};
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("ikeep\x1b");
    std::thread::sleep(Duration::from_millis(200));
    support::put_registers(&server, &[RegisterWrite {
        kind: RegisterWriteKind::Delete,
        text: "from the other client\n".into(),
        shape: RegisterShape::Linewise,
    }]);

    // The push races the key, so `p` is sent until the line appears.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let put = loop {
        session.send("p");
        if session.wait_until(Duration::from_millis(700), |screen| screen_contains_str(screen, "from the other client")) {
            break true;
        }
        if std::time::Instant::now() > deadline {
            break false;
        }
    };
    assert!(put, "`p` never put the other client's write: {}", session.dump("after the push"));
    assert!(session.clipboard().is_empty(), "a push never reaches the clipboard: {:?}", session.clipboard());
}

/// Deleting a line with `dd` in a kernel vi session reaches compose's shared
/// vi registers so `p` in compose puts that line after leaving vi.
#[test]
fn a_dd_in_a_kernel_vi_session_is_put_by_p_in_compose() {
    let _serial = serial();
    let (_server, _key_dir, session) = spawn_session(24, 100);
    wait_for_attach(&session);

    session.send(":!vi /config/rc/lib/create/S16-handoff.kai\r");
    let in_editor = |screen: &vt100::Screen| {
        screen_contains_str(screen, "S16-handoff.kai") && !screen_contains(screen, '\u{276f}')
    };
    assert!(
        session.wait_until(Duration::from_secs(15), in_editor),
        "vi never opened: {}",
        session.dump("vi")
    );
    assert!(
        session.wait_until(Duration::from_secs(15), |screen| {
            screen_contains_str(screen, "inject a character")
        }),
        "the editor never drew the file: {}",
        session.dump("vi loaded")
    );

    // Delete the first line (`dd`) and quit without saving (`:q!`).
    session.send("ggdd");
    std::thread::sleep(Duration::from_millis(250));
    session.send(":q!\r");
    assert!(
        session.wait_until(Duration::from_secs(10), |screen| screen_contains(screen, '\u{276f}')),
        "the editor did not close: {}",
        session.dump("quit")
    );

    // `p` in compose must put the line deleted in kernel vi.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let put = loop {
        session.send("p");
        if session.wait_until(Duration::from_millis(700), |screen| {
            screen_contains_str(screen, "inject a character")
        }) {
            break true;
        }
        if std::time::Instant::now() > deadline {
            break false;
        }
    };
    assert!(
        put,
        "`p` in compose never put the line deleted with `dd` in kernel vi: {}",
        session.dump("after p")
    );
}

/// `:regpull` replaces compose's registers with the kernel's copy and says
/// how many came back.
#[test]
fn regpull_reports_the_registers_the_kernel_returned() {
    let _serial = serial();
    let (server, _key_dir, session) = spawn_session(24, 80);
    wait_for_attach(&session);

    session.send("ione\x1b");
    std::thread::sleep(Duration::from_millis(200));
    session.send("dd");
    wait_for_kernel_register(&server, Duration::from_secs(10), |text| text == "one\n");
    session.send(":regpull\r");
    let pulled = session.wait_until(Duration::from_secs(10), |screen| screen_contains_str(screen, "registers pulled from the kernel"));
    assert!(pulled, "no regpull note: {}", session.dump("after :regpull"));
}

/// Failing OTLP exporter construction logs to `tui.log` and degrades to local
/// logging rather than aborting the TUI, and an unreachable OTLP collector
/// prints no OTel teardown noise onto the pty on exit.
#[test]
fn otlp_exporter_failure_and_unreachable_shutdown_stay_off_the_terminal() {
    let _serial = serial();

    // 1. Failing exporter construction (`https://` without tonic TLS roots)
    // must not panic at startup; it logs a warning and attaches normally.
    let (server, key_dir, mut session) = spawn_session_with_env(
        24,
        80,
        &[("OTEL_EXPORTER_OTLP_ENDPOINT", "https://127.0.0.1:4317")],
    );
    let log_path = TuiSession::log_path(&key_dir.path().join("id_ed25519"));
    let _ = server;
    wait_for_attach(&session);
    quit(&mut session);
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log_text.contains("OpenTelemetry"),
        "expected degraded OTel startup warning in tui.log, got:\n{log_text}",
    );

    // 2. An unreachable OTLP collector builds its lazy tonic channel, then
    // fails during `OtelGuard::drop`; nothing may print onto the pty on exit.
    let (_server2, _key_dir2, mut session2) = spawn_session_with_env(
        24,
        80,
        &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")],
    );
    wait_for_attach(&session2);
    quit(&mut session2);
    let screen = session2.screen_text().join("\n");
    assert!(
        !screen.contains("OTel") && !screen.contains("panicked"),
        "OTel error leaked onto the terminal:\n{screen}",
    );
}
