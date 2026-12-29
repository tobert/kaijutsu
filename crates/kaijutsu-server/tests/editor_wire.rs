//! Editor RPCs and push updates through a real SSH connection.
//!
//! The kernel owns editor state. These tests verify remote input, file reads,
//! shared input attribution, rollback, and updates delivered to renderers.

use crate::common;
use common::{create_context};

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use capnp::capability::Promise;
use kaijutsu_client::ui_capnp::editor_events;

use tokio::sync::broadcast::Receiver;

use common::{connect_client, run_local, start_server};
use kaijutsu_client::{EditorState, EditorYank, ServerEvent, editor_events_channel};

/// A script the server seeds into rc on a fresh kernel — guaranteed to
/// exist, so `editorOpen` binds to a real block backing an rc host file.
const RC_PATH: &str = "/config/rc/actor/create/S00-stance.kai";

#[test]
fn editor_input_and_rollback_use_the_authenticated_player() {
    run_local(|| async {
        let (addr, owner) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&handle, "editor-input-actor").await.unwrap();
        let actor = owner.kernel_db.lock().get_context(context).unwrap().unwrap().created_by;
        let (session, _) = owner.kernel.editor_open_as(RC_PATH, Some(kaijutsu_kernel::editor::EditorOpener {
            principal: actor, performer: actor, reviewer: None, context_id: context,
            session_id: kaijutsu_types::SessionId::new(),
        })).await.unwrap();
        let target = kaijutsu_kernel::editor::resolve_editor_target(RC_PATH, owner.kernel.file_cache())
            .await.unwrap();
        let original = owner.documents.get_non_draft_snapshot(target.context_id, &target.block_id)
            .unwrap().unwrap().content;
        let assert_actor = || assert_eq!(owner.documents.get(target.context_id).unwrap().doc.principal_id(), actor,
            "an editor mutation must use the authenticated player, not the store default");

        let state = handle.editor_keys(session.as_u64(), "iKEY<Esc>").await.unwrap();
        assert!(state.text.starts_with("KEY"));
        assert_actor();
        let state = handle.editor_insert(session.as_u64(), "PASTE").await.unwrap();
        assert!(state.text.contains("PASTE"));
        assert_actor();
        handle.editor_quit(session.as_u64()).await.unwrap();
        assert_actor();
        let restored = owner.documents.get_non_draft_snapshot(target.context_id, &target.block_id)
            .unwrap().unwrap();
        assert_eq!(restored.content, original);
        owner.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

/// A connection whose principal did not open the session cannot type into it
/// or read it: `editorKeys`, `editorInsert`, `editorSave`, `editorQuit` and
/// `editorState` refuse and the buffer stays as it was.
#[test]
fn another_principals_connection_cannot_type_into_an_editor_over_the_wire() {
    run_local(|| async {
        let (addr, owner) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&handle, "editor-not-yours").await.unwrap();
        let opener = kaijutsu_types::PrincipalId::new();
        let (session, initial) = owner.kernel.editor_open_as(RC_PATH, Some(kaijutsu_kernel::editor::EditorOpener {
            principal: opener, performer: opener, reviewer: None, context_id: context,
            session_id: kaijutsu_types::SessionId::new(),
        })).await.unwrap();

        let keys = handle.editor_keys(session.as_u64(), "iINTRUDER<Esc>").await.unwrap_err().to_string();
        assert!(keys.contains("only its opener"), "{keys}");
        let paste = handle.editor_insert(session.as_u64(), "INTRUDER").await.unwrap_err().to_string();
        assert!(paste.contains("only its opener"), "{paste}");
        let save = handle.editor_save(session.as_u64()).await.unwrap_err().to_string();
        assert!(save.contains("only its opener"), "{save}");
        let quit = handle.editor_quit(session.as_u64()).await.unwrap_err().to_string();
        assert!(quit.contains("only its opener"), "{quit}");
        let read = handle.editor_state(session.as_u64()).await.unwrap_err().to_string();
        assert!(read.contains("only its opener") && !read.contains(&initial.text), "{read}");
        assert_eq!(owner.kernel.editor_state_for(session, opener).unwrap().text, initial.text, "the session survives");
        owner.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

/// Over the wire, the opener's `:r !cmd` changes nothing and reports "Not an
/// editor command".
#[test]
fn colon_r_bang_is_not_an_editor_command_over_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let after = kernel.editor_keys(opened.session, ":r !echo pwned<CR>").await.unwrap();
        assert_eq!(after.text, opened.text);
        assert!(!after.dirty);
        assert!(after.message.as_deref().unwrap_or("").contains("Not an editor command"), "{after:?}");
    });
}

/// A session the wire `editorOpen` opened for principal A takes no keys from
/// principal B, while A's other connection still types.
#[test]
fn a_headless_wire_session_refuses_another_principals_keys() {
    run_local(|| async {
        let p = register_players().await;
        let session = p.a1.editor_open(RC_PATH).await.unwrap().session;
        let err = p.other.editor_keys(session, "iB<Esc>").await.unwrap_err().to_string();
        assert!(err.contains("only its opener"), "{err}");
        let err = p.other.editor_insert(session, "B").await.unwrap_err().to_string();
        assert!(err.contains("only its opener"), "{err}");
        let err = p.other.editor_state(session).await.unwrap_err().to_string();
        assert!(err.contains("only its opener"), "{err}");
        let st = p.a2.editor_keys(session, "iA<Esc>").await.unwrap();
        assert!(st.text.starts_with('A'), "the owner's other connection types");
        assert_eq!(p.a2.editor_state(session).await.unwrap().text, st.text, "and reads it");
        p.a1.editor_quit(session).await.unwrap();
    });
}

/// `vi a b` over the wire: one session over both files, `:n` moves it, the
/// state carries the current path and the list position, and opening one of
/// the files again as the same person joins that session.
#[test]
fn an_argument_list_moves_over_the_wire_and_a_second_open_joins_it() {
    run_local(|| async {
        const SECOND: &str = "/config/rc/actor/create/S10-binding.kai";
        let (addr, owner) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&handle, "editor-argument-list").await.unwrap();
        let (callback, mut rx) = editor_events_channel(64);
        handle.subscribe_editor(callback).await.unwrap();

        let ann = owner.kernel_db.lock().get_context(context).unwrap().unwrap().created_by;
        let opener = || kaijutsu_kernel::editor::EditorOpener {
            principal: ann, performer: ann, reviewer: None, context_id: context,
            session_id: kaijutsu_types::SessionId::new(),
        };
        let paths = vec![RC_PATH.to_string(), SECOND.to_string()];
        let (session, _) = owner.kernel.editor_open_signaled(&paths, Some(opener())).await.unwrap();
        let session = session.as_u64();

        let state = handle.editor_state(session).await.unwrap();
        assert_eq!((state.path.as_str(), state.arg_index, state.arg_count), (RC_PATH, 0, 2));

        let moved = handle.editor_keys(session, ":n<CR>").await.unwrap();
        assert_eq!((moved.path.as_str(), moved.arg_index, moved.arg_count), (SECOND, 1, 2));
        assert_eq!(moved.session, session, "the session id survives the move");
        let pushed = recv_state_for(&mut rx, session).await;
        assert_eq!((pushed.path.as_str(), pushed.arg_index), (SECOND, 1));

        let (joined, st) = owner
            .kernel
            .editor_open_signaled(&[RC_PATH.to_string()], Some(opener()))
            .await
            .unwrap();
        assert_eq!(joined.as_u64(), session, "a second open of a listed file joins its session");
        assert_eq!((st.path.as_str(), st.arg_index), (RC_PATH, 0));
        let pushed = recv_state_for(&mut rx, session).await;
        assert_eq!(pushed.path, RC_PATH, "renderers of the joined session follow the move");

        handle.editor_quit(session).await.unwrap();
        assert_eq!(recv_closed(&mut rx).await, session);
        owner.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

/// One server, two connections of the root principal and one of another.
struct RegisterPlayers {
    _clients: Vec<kaijutsu_client::RpcClient>,
    a1: kaijutsu_client::KernelHandle,
    a2: kaijutsu_client::KernelHandle,
    other: kaijutsu_client::KernelHandle,
    rx_a1: Receiver<ServerEvent>,
    rx_a2: Receiver<ServerEvent>,
    rx_other: Receiver<ServerEvent>,
}

async fn register_players() -> RegisterPlayers {
    use russh::keys::{Algorithm, PrivateKey};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
    common::register_root_key(addr, config.root_key());
    let other_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    kaijutsu_server::AuthDb::open(config.auth_db_path.as_ref().expect("an ephemeral config has an auth db"))
        .unwrap()
        .add_key(kaijutsu_types::PrincipalId::new(), other_key.public_key(), Some("other"))
        .unwrap();
    tokio::task::spawn_local(async move {
        kaijutsu_server::SshServer::new(config).run_on_listener(listener).await.unwrap();
    });
    tokio::task::yield_now().await;

    let a1_client = connect_client(addr).await;
    let a2_client = connect_client(addr).await;
    let other_client = {
        let ssh_config = kaijutsu_client::SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "other".to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(std::sync::Arc::new(other_key)),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(ssh_config);
        let channel = ssh.connect().await.unwrap();
        let mut client = kaijutsu_client::RpcClient::new(channel.into_stream()).await.unwrap();
        client.retain_ssh_session(ssh);
        client
    };
    let (a1, _) = a1_client.bind_kernel().await.unwrap();
    let (a2, _) = a2_client.bind_kernel().await.unwrap();
    let (other, _) = other_client.bind_kernel().await.unwrap();
    let mut receivers = Vec::new();
    for handle in [&a1, &a2, &other] {
        let (callback, rx) = editor_events_channel(64);
        handle.subscribe_editor(callback).await.unwrap();
        receivers.push(rx);
    }
    let rx_other = receivers.pop().unwrap();
    let rx_a2 = receivers.pop().unwrap();
    let rx_a1 = receivers.pop().unwrap();
    RegisterPlayers { _clients: vec![a1_client, a2_client, other_client], a1, a2, other, rx_a1, rx_a2, rx_other }
}

/// Drain until a register write arrives. Pushes for `own` sessions are
/// stepped over; a push for any other session, or an open, was meant for
/// someone else and fails the test.
async fn recv_register_write(rx: &mut Receiver<ServerEvent>, own: &[u64]) -> (u64, kaijutsu_types::editor::RegisterWrite) {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(ServerEvent::RegisterWrite { seq, write })) => return (seq, write),
            Ok(Ok(ServerEvent::EditorStateChanged { state })) if own.contains(&state.session) => continue,
            Ok(Ok(ServerEvent::EditorClosed { session_id })) if own.contains(&session_id) => continue,
            Ok(Ok(other)) => panic!("a push this connection's principal should never get: {other:?}"),
            Ok(Err(e)) => panic!("editor push channel error: {e}"),
            Err(_) => panic!("timed out waiting for a RegisterWrite push"),
        }
    }
}

fn reg_write(kind: kaijutsu_types::editor::RegisterWriteKind, text: &str) -> kaijutsu_types::editor::RegisterWrite {
    kaijutsu_types::editor::RegisterWrite { kind, text: text.to_string(), shape: kaijutsu_types::editor::RegisterShape::Linewise }
}

/// A put from one connection reaches the same player's other connection and
/// not itself; another player gets nothing; `registersGet` is the kernel's
/// copy. Each "gets nothing" is read against a later write that does
/// arrive on that connection: the push channel is ordered, so the first
/// register write it sees must be that later one.
#[test]
fn a_register_put_reaches_the_players_other_connections_only() {
    use kaijutsu_types::editor::RegisterWriteKind;
    run_local(|| async {
        let mut p = register_players().await;
        let deleted = reg_write(RegisterWriteKind::Delete, "from a1\n");
        p.a1.registers_put(&[deleted.clone()]).await.unwrap();
        assert_eq!(recv_register_write(&mut p.rx_a2, &[]).await, (1, deleted.clone()));

        let cells = p.a2.registers_get().await.unwrap();
        assert_eq!(cells.iter().map(|c| (c.name, c.text.as_str())).collect::<Vec<_>>(), [('"', "from a1\n"), ('1', "from a1\n")]);
        assert!(p.other.registers_get().await.unwrap().is_empty(), "another player's registers are their own");

        let yanked = reg_write(RegisterWriteKind::Yank, "from a2\n");
        p.a2.registers_put(&[yanked.clone()]).await.unwrap();
        assert_eq!(recv_register_write(&mut p.rx_a1, &[]).await, (2, yanked), "a1's own put never came back to it");

        let session = p.other.editor_open(RC_PATH).await.unwrap().session;
        p.other.editor_keys(session, "\"qyy").await.unwrap();
        let (seq, got) = recv_register_write(&mut p.rx_other, &[session]).await;
        assert_eq!(got.kind, RegisterWriteKind::Named('q'), "the first write the other player sees is their own");
        assert_eq!(seq, 1, "the other player's writes are numbered on their own");
        p.other.editor_quit(session).await.unwrap();
    });
}

/// A kernel vi session's `dd` reaches every connection of the player who
/// typed it, the typing one included, and no other player's.
#[test]
fn a_kernel_vi_delete_reaches_every_connection_of_the_typist() {
    use kaijutsu_types::editor::RegisterWriteKind;
    run_local(|| async {
        let mut p = register_players().await;
        let session = p.a1.editor_open(RC_PATH).await.unwrap().session;
        let first_line = p.a1.editor_state(session).await.unwrap().text.split('\n').next().unwrap().to_string();
        p.a1.editor_keys(session, "dd").await.unwrap();
        let expected = (1, reg_write(RegisterWriteKind::Delete, &format!("{first_line}\n")));
        assert_eq!(recv_register_write(&mut p.rx_a1, &[session]).await, expected, "the typing connection gets it too");
        assert_eq!(recv_register_write(&mut p.rx_a2, &[session]).await, expected);
        assert_eq!(p.a2.registers_get().await.unwrap()[0].text, format!("{first_line}\n"));

        let mine = p.other.editor_open(RC_PATH).await.unwrap().session;
        p.other.editor_keys(mine, "yy").await.unwrap();
        assert_eq!(
            recv_register_write(&mut p.rx_other, &[mine]).await.1.kind,
            RegisterWriteKind::Yank,
            "the first write the other player sees is their own yank, not a1's delete"
        );
        p.a1.editor_quit(session).await.unwrap();
        p.other.editor_quit(mine).await.unwrap();
    });
}

/// Drain the editor push channel until a `EditorStateChanged` arrives (or fail
/// loud on timeout — a missing push is the bug this test exists to catch).
async fn recv_state(rx: &mut Receiver<ServerEvent>) -> EditorState {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(ServerEvent::EditorStateChanged { state })) => return state,
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => panic!("editor push channel error: {e}"),
            Err(_) => panic!("timed out waiting for an EditorStateChanged push"),
        }
    }
}

/// Drain the push channel until a `EditorStateChanged` for a *specific* session
/// arrives (other sessions' pushes are stepped over).
async fn recv_state_for(rx: &mut Receiver<ServerEvent>, session: u64) -> EditorState {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(ServerEvent::EditorStateChanged { state })) if state.session == session => {
                return state;
            }
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => panic!("editor push channel error: {e}"),
            Err(_) => panic!("timed out waiting for session {session}'s EditorStateChanged"),
        }
    }
}

/// Drain until an `EditorClosed` arrives.
async fn recv_closed(rx: &mut Receiver<ServerEvent>) -> u64 {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(ServerEvent::EditorClosed { session_id })) => return session_id,
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => panic!("editor push channel error: {e}"),
            Err(_) => panic!("timed out waiting for an EditorClosed push"),
        }
    }
}

#[test]
fn editor_open_keys_state_push_and_rollback_over_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        // Subscribe to the push channel BEFORE editing, so we can't miss the event.
        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        // Open a kernel-seeded rc script over the wire. A freshly opened block
        // is clean and binds to the block backing that host file.
        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        assert!(!opened.dirty, "a freshly opened block must be clean");
        let session = opened.session;
        let original = opened.text.clone();
        assert!(!original.is_empty(), "the seeded rc script has content");

        // Feed keys: insert 'Z' at the start. The keys() RPC returns the new
        // state, so the typing client never needs the push.
        let after = kernel.editor_keys(session, "iZ<Esc>").await.unwrap();
        assert_eq!(after.session, session);
        assert_eq!(after.text, format!("Z{original}"));
        assert!(after.dirty, "buffer diverged from the open checkpoint");

        // The SAME state must independently arrive on the push channel, which a
        // second renderer relies on.
        let pushed = recv_state(&mut rx).await;
        assert_eq!(pushed.session, session);
        assert_eq!(
            pushed.text, after.text,
            "pushed state must match the keys() return"
        );
        assert!(pushed.dirty);

        // editorState reads back the same buffer.
        let polled = kernel.editor_state(session).await.unwrap();
        assert_eq!(polled.text, after.text, "editorState matches after keys");

        // Quit: ZQ rolls the block back to the open checkpoint and pushes Closed.
        kernel.editor_quit(session).await.unwrap();
        assert_eq!(recv_closed(&mut rx).await, session, "quit pushes Closed");

        // Re-open to prove the rollback restored the original text faithfully
        // (mirror onto / off the kernel block is lossless over the wire).
        let reopened = kernel.editor_open(RC_PATH).await.unwrap();
        assert_eq!(
            reopened.text, original,
            "ZQ rollback restored the block byte-for-byte"
        );
        assert!(!reopened.dirty, "the rolled-back block re-opens clean");
        kernel.editor_quit(reopened.session).await.unwrap();
    });
}

/// A yank travels on the reply to the keys that made it. A delete and a
/// plain motion reply with none. A second connection watching the session
/// sees the state push for the yank, and `ServerEvent::EditorStateChanged`
/// carries an `EditorState` with no yank field to write a clipboard from.
#[test]
fn a_yank_rides_the_reply_to_the_keys_that_made_it() {
    run_local(|| async {
        let addr = start_server().await;
        let typist = connect_client(addr).await;
        let (kernel, _) = typist.bind_kernel().await.unwrap();
        let watcher = connect_client(addr).await;
        let (watching, _) = watcher.bind_kernel().await.unwrap();
        let (callback, mut rx) = editor_events_channel(64);
        watching.subscribe_editor(callback).await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let first_line = opened.text.lines().next().unwrap().to_string();

        let yanked = kernel.editor_keys_reply(session, "yy").await.unwrap();
        assert_eq!(
            yanked.yank,
            Some(EditorYank { text: format!("{first_line}\n"), linewise: true }),
            "yy replies with the line"
        );
        let pushed = recv_state_for(&mut rx, session).await;
        assert_eq!(pushed.text, yanked.state.text, "the watcher still sees the state");

        let word = kernel.editor_keys_reply(session, "yw").await.unwrap();
        let yank = word.yank.expect("yw yanks");
        assert!(!yank.linewise && !yank.text.is_empty());

        let moved = kernel.editor_keys_reply(session, "j").await.unwrap();
        assert_eq!(moved.yank, None, "a motion yanks nothing");
        let deleted = kernel.editor_keys_reply(session, "dd").await.unwrap();
        assert_eq!(deleted.yank, None, "a delete is not a yank");

        kernel.editor_quit(session).await.unwrap();
    });
}

#[test]
fn lt_and_navigation_tokens_travel_over_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let original = opened.text.clone();

        // `<lt>` types a literal `<`. `<End>` moves off it, `<Home>` comes back,
        // and `<Del>` removes the `<` under the cursor.
        let typed = kernel.editor_keys(session, "i<lt><Esc>").await.unwrap();
        assert_eq!(typed.text, format!("<{original}"));
        let end = kernel.editor_keys(session, "<End>").await.unwrap();
        assert!(end.cursor > 0, "<End> moved off the start of the line");
        let home = kernel.editor_keys(session, "<Home>").await.unwrap();
        assert_eq!(home.cursor, 0, "<Home> returned to the start");
        let deleted = kernel.editor_keys(session, "<Del>").await.unwrap();
        assert_eq!(deleted.text, original, "<Del> removed the typed `<`");

        kernel.editor_quit(session).await.unwrap();
    });
}

#[test]
#[allow(clippy::single_range_in_vec_init)] // a span list holding one `Range` is the intended value
fn visual_selection_travels_over_the_wire() {
    // The renderers draw a visual-mode highlight from `EditorState.selection`
    // alone: the keys() return and the push both carry it, and leaving visual
    // mode clears it.
    use kaijutsu_types::editor::{EditorSelection, SelectionShape};
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        assert_eq!(opened.selection, None, "a fresh session selects nothing");
        let first_line = opened.text.split('\n').next().unwrap().chars().count();
        assert!(first_line >= 2, "the seeded rc script's first line has two chars to select");

        let charwise = kernel.editor_keys(session, "vl").await.unwrap();
        let expected = EditorSelection { shape: SelectionShape::Charwise, spans: vec![0..2] };
        assert_eq!(charwise.selection.as_ref(), Some(&expected));
        let pushed = recv_state_for(&mut rx, session).await;
        assert_eq!(pushed.selection, Some(expected), "the push carries the selection");

        // The line break is selected too, except at the end of the text.
        let line_end = (first_line + 1).min(opened.text.chars().count());
        let linewise = kernel.editor_keys(session, "V").await.unwrap();
        assert_eq!(
            linewise.selection,
            Some(EditorSelection { shape: SelectionShape::Linewise, spans: vec![0..line_end] }),
            "V selects the whole first line"
        );

        let normal = kernel.editor_keys(session, "<Esc>").await.unwrap();
        assert_eq!(normal.selection, None, "Esc clears the selection on the wire");
        let polled = kernel.editor_state(session).await.unwrap();
        assert_eq!(polled.selection, None);

        kernel.editor_quit(session).await.unwrap();
    });
}

#[test]
fn editor_insert_pastes_at_the_cursor_and_pushes_over_the_wire() {
    // `editorInsert` lands text at the cursor without touching the session's
    // mode, and mirrors + pushes exactly like `editorKeys`.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let original = opened.text.clone();

        // Enter insert mode (no Esc), then paste — the session must stay in
        // insert mode.
        let insert_mode = kernel.editor_keys(session, "i").await.unwrap();
        assert_eq!(insert_mode.mode.as_deref(), Some("-- INSERT --"));
        let _ = recv_state(&mut rx).await; // the "i" keystroke's own push

        let after = kernel.editor_insert(session, "PASTED").await.unwrap();
        assert_eq!(after.text, format!("PASTED{original}"), "text lands at the cursor");
        assert_eq!(
            after.mode.as_deref(),
            Some("-- INSERT --"),
            "a paste in insert mode must not leave insert mode"
        );
        assert!(after.dirty);

        // The same state independently arrives on the push channel.
        let pushed = recv_state(&mut rx).await;
        assert_eq!(pushed.session, session);
        assert_eq!(pushed.text, after.text, "pushed state must match the insert's return");

        // editorState confirms the block mirror, over the wire.
        let polled = kernel.editor_state(session).await.unwrap();
        assert_eq!(polled.text, after.text, "editorState matches after insert");

        kernel.editor_quit(session).await.unwrap();
    });
}

#[test]
fn editor_insert_refuses_while_the_command_line_is_open_over_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let original = opened.text.clone();

        // Open the ':' bar without submitting.
        let typing = kernel.editor_keys(session, ":w").await.unwrap();
        assert_eq!(typing.command_line.as_deref(), Some(":w"));

        let after = kernel
            .editor_insert(session, "PASTED")
            .await
            .expect("a refused paste does not error the RPC");
        assert_eq!(after.text, original, "the buffer is untouched");
        assert!(
            after.message.is_some(),
            "the refusal reports on the status line"
        );
        assert_eq!(
            after.command_line.as_deref(),
            Some(":w"),
            "the bar stays open"
        );

        kernel.editor_keys(session, "<Esc>").await.unwrap();
        kernel.editor_keys(session, ":q!<CR>").await.unwrap();
    });
}

#[test]
fn editor_save_clears_dirty_and_pushes_over_the_wire() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;

        let edited = kernel.editor_keys(session, "iQ<Esc>").await.unwrap();
        assert!(edited.dirty);
        let _ = recv_state(&mut rx).await; // the keys push

        // Save checkpoints the buffer: dirty flips false, and a push reflects it.
        let saved = kernel.editor_save(session).await.unwrap();
        assert!(!saved.dirty, "save must clear dirty");
        let pushed = recv_state(&mut rx).await;
        assert!(!pushed.dirty, "the save push carries the now-clean state");
        assert_eq!(pushed.text, saved.text);

        // The server is ephemeral per test, so no restoration is needed; just
        // close the session cleanly.
        kernel.editor_quit(session).await.unwrap();
    });
}

#[test]
fn a_peer_edit_reconciles_and_pushes_merged_state_to_a_sibling_session() {
    // Two editor sessions bound to the SAME block. When A writes, the server's
    // editor reconciler must merge A's edit into B's stale buffer and push B's
    // new state, though B made no edit.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        // Two sessions on the same rc path → both bind to the same owning block.
        let a = kernel.editor_open(RC_PATH).await.unwrap();
        let b = kernel.editor_open(RC_PATH).await.unwrap();
        assert_ne!(a.session, b.session, "distinct session handles");
        let original = b.text.clone();
        assert!(!b.dirty, "B opens clean");

        // Session A inserts 'Z' at the start; the edit mirrors onto the shared
        // kernel block and emits a block.text_ops the reconciler observes.
        let a_after = kernel.editor_keys(a.session, "iZ<Esc>").await.unwrap();
        assert_eq!(a_after.text, format!("Z{original}"));

        // The reconciler pushes the merged state to B (the sibling that did NOT
        // edit). B's buffer was stale; now it reflects A's edit.
        let b_pushed = recv_state_for(&mut rx, b.session).await;
        assert_eq!(
            b_pushed.text, a_after.text,
            "B must see A's edit merged into its buffer"
        );
        assert!(b_pushed.dirty, "B's buffer now differs from the checkpoint it opened on");

        kernel.editor_quit(a.session).await.unwrap();
        kernel.editor_quit(b.session).await.unwrap();
    });
}

#[test]
fn colon_commands_save_and_close_over_the_wire() {
    // A `:wq` keystroke stream through `editorKeys` must save the edit and
    // close the session (pushing Closed), and the in-progress `:`-line must
    // surface on `command_line` so a renderer can draw it without tracking mode.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let (callback, mut rx) = editor_events_channel(64);
        kernel.subscribe_editor(callback).await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let original = opened.text.clone();

        // Edit, then type the `:`-line partially: the command line surfaces on
        // the returned state (the strip a renderer draws).
        kernel.editor_keys(session, "iZ<Esc>").await.unwrap();
        let typing = kernel.editor_keys(session, ":w").await.unwrap();
        assert_eq!(
            typing.command_line.as_deref(),
            Some(":w"),
            "the in-progress :-line rides the state over the wire"
        );

        // Complete `:wq<CR>`: saves the edit and closes the session.
        let _ = recv_state(&mut rx).await; // drain prior pushes opportunistically
        kernel.editor_keys(session, "q<CR>").await.unwrap();
        assert_eq!(recv_closed(&mut rx).await, session, ":wq pushes Closed");

        // Re-open: `:wq` kept the inserted text (save+quit), unlike ZQ.
        let reopened = kernel.editor_open(RC_PATH).await.unwrap();
        assert_eq!(
            reopened.text,
            format!("Z{original}"),
            ":wq persisted the edit on the block"
        );
        assert!(reopened.command_line.is_none(), "a fresh open has no :-line");
        // Ephemeral server per test; just close the session cleanly (clean → :q).
        kernel.editor_keys(reopened.session, ":q<CR>").await.unwrap();
    });
}

#[test]
fn colon_substitute_edits_the_block_over_the_wire() {
    // `:s` edits the block through `editorKeys`. Prepend a known marker so there
    // is something deterministic to substitute, then read the result back.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;
        let original = opened.text.clone();

        // Insert "AAA " at the start so the buffer begins with a known token.
        let primed = kernel.editor_keys(session, "iAAA <Esc>").await.unwrap();
        assert_eq!(primed.text, format!("AAA {original}"));

        // Substitute the marker (first match on the current line).
        let after = kernel.editor_keys(session, ":s/AAA/ZZZ/<CR>").await.unwrap();
        assert!(after.text.starts_with("ZZZ "), "':s' replaced the marker: {:?}", &after.text[..8.min(after.text.len())]);
        assert_eq!(after.command_line, None, "the bar closed after submit");

        // editorState confirms the block holds the substitution over the wire.
        let polled = kernel.editor_state(session).await.unwrap();
        assert_eq!(polled.text, after.text, "block matches after :s");

        // Discard so the seeded rc isn't left mutated (ephemeral server anyway).
        kernel.editor_keys(session, ":q!<CR>").await.unwrap();
    });
}

#[test]
fn unknown_colon_command_reports_on_the_status_line_over_the_wire() {
    // An unknown `:command` must NOT error the `editorKeys` call: it returns a
    // normal state carrying the vim-E492 message, session still open.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;

        let after = kernel
            .editor_keys(session, ":frobnicate<CR>")
            .await
            .expect("a bad command does not error the RPC");
        let msg = after.message.expect("a status message rode the wire");
        assert!(msg.contains("Not an editor command"), "got: {msg}");
        assert_eq!(after.text, opened.text, "the buffer is untouched");

        // The session is still alive: editorState answers and the message has
        // cleared (it's transient, set only on the offending submit's push).
        let polled = kernel.editor_state(session).await.unwrap();
        assert_eq!(polled.message, None, "the status message is transient");

        kernel.editor_keys(session, ":q!<CR>").await.unwrap();
    });
}

#[test]
fn dirty_quit_refusal_reports_on_the_status_line_over_the_wire() {
    // `:q` on a dirty buffer refuses on the STATUS LINE (vim E37), not as an
    // RPC error.
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let opened = kernel.editor_open(RC_PATH).await.unwrap();
        let session = opened.session;

        kernel.editor_keys(session, "iZ<Esc>").await.unwrap(); // dirty
        let after = kernel
            .editor_keys(session, ":q<CR>")
            .await
            .expect("a dirty :q does not error the RPC");
        let msg = after.message.expect("the refusal rode the state");
        assert!(msg.contains("No write since last change"), "got: {msg}");
        assert_eq!(after.command_line, None, "the stale :q line is gone");

        // Session alive; `:q!` discards (rolls back — sole session) and closes.
        kernel
            .editor_keys(session, ":q!<CR>")
            .await
            .expect(":q! closes the refused session");
    });
}

#[test]
fn read_only_model_shell_cannot_drive_editor_mutations_over_the_wire() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
        common::register_root_key(addr, config.root_key());
        let rc_dir = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT).join("tester");
        let auth_path = rc_dir.join("authority.toml");
        let existing = std::fs::read_to_string(&auth_path).unwrap();
        let updated = existing.replace("optional = [\"drive\"]", "optional = [\"drive\", \"facade:shell_readonly\"]");
        assert_ne!(updated, existing, "expected ephemeral tester authority.toml to contain optional = [\"drive\"]");
        std::fs::write(&auth_path, updated).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            kaijutsu_server::SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let _owner = rx.await.unwrap();
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let contexts = kernel.list_contexts().await.unwrap();
        let context = kaijutsu_client::choose_parent(None, &contexts).unwrap().context_id;
        kernel.join_context(context, "readonly-editor").await.unwrap();
        let grant = kernel.execute_kj_quiet(context,
            &["binding".into(), "allow".into(), "facade:shell_readonly".into(), context.to_string()]).await.unwrap();
        assert_eq!(grant.exit_code, 0, "{grant:?}");
        let opened = kernel.execute_kj(context, &["vi".into(), "open".into(), RC_PATH.into()]).await.unwrap();
        assert_eq!(opened.exit_code, 0, "{opened:?}");
        let session = opened.data.unwrap()["session"].as_u64().unwrap();
        let original = kernel.editor_state(session).await.unwrap();
        for command in [
            format!("kj vi keys {session} 'iX<Esc>'"),
            "kj block $(echo create) --role user --kind text --content must-not-land".to_string(),
            "block_create --role user --kind text --content must-not-land".to_string(),
        ] {
            let quoted = command.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$");
            let (_, content, status) = common::shell_exec_wait(&kernel,
                &format!("shell_readonly --command \"{quoted}\""), context).await;
            assert_eq!(status, kaijutsu_types::Status::Error, "{command}: {content}");
            assert!(content.contains("read-only"), "{command}: {content}");
        }
        let unchanged = kernel.editor_state(session).await.unwrap();
        assert_eq!(unchanged.text, original.text);
        assert_eq!(unchanged.dirty, original.dirty);
        let (_, content, status) = common::shell_exec_wait(&kernel,
            "shell_readonly --command 'kj vi list'", context).await;
        assert_eq!(status, kaijutsu_types::Status::Done, "{content}");
        let direct = kernel.editor_keys(session, "iX<Esc>").await.unwrap();
        assert_eq!(direct.text, format!("X{}", original.text), "the opener's own connection can type");
        kernel.editor_keys(session, ":q!<CR>").await.unwrap();
    });
}

/// The wire close settles like `kj vi quit`: the rollback marks the file
/// dirty, and since its text equals disk again the close leaves no swap row
/// and no recovery record.
#[test]
fn wire_quit_settles_the_rolled_back_file_and_deletes_the_record() {
    run_local(|| async {
        let (addr, owner) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&handle, "editor-quit-settle").await.unwrap();
        let opener = owner.kernel_db.lock().get_context(context).unwrap().unwrap().created_by;
        let (session, _) = owner.kernel.editor_open_as(RC_PATH, Some(kaijutsu_kernel::editor::EditorOpener {
            principal: opener, performer: opener, reviewer: None, context_id: context,
            session_id: kaijutsu_types::SessionId::new(),
        })).await.unwrap();
        handle.editor_keys(session.as_u64(), "iKEY<Esc>").await.unwrap();
        assert_eq!(owner.kernel_db.lock().list_editor_recoveries().unwrap().len(), 1);

        handle.editor_quit(session.as_u64()).await.unwrap();

        assert!(owner.kernel_db.lock().list_editor_recoveries().unwrap().is_empty(), "the close deleted the record");
        assert!(
            owner.kernel_db.lock().get_dirty_file_buffer(RC_PATH).unwrap().is_none(),
            "the rollback equals disk, so the wire close left no swap row"
        );
        owner.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

/// Every push comes back as an error.
struct FailingEditorEvents;

#[allow(refining_impl_trait)]
impl editor_events::Server for FailingEditorEvents {
    fn on_editor_state(self: Rc<Self>, _: editor_events::OnEditorStateParams, _: editor_events::OnEditorStateResults) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::failed("this renderer is broken".into()))
    }
    fn on_editor_closed(self: Rc<Self>, _: editor_events::OnEditorClosedParams, _: editor_events::OnEditorClosedResults) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::failed("this renderer is broken".into()))
    }
    fn on_editor_open(self: Rc<Self>, _: editor_events::OnEditorOpenParams, _: editor_events::OnEditorOpenResults) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::failed("this renderer is broken".into()))
    }
    fn on_register_write(self: Rc<Self>, _: editor_events::OnRegisterWriteParams, _: editor_events::OnRegisterWriteResults) -> Promise<(), capnp::Error> {
        Promise::err(capnp::Error::failed("this renderer is broken".into()))
    }
}

/// A client without `onEditorOpen` and `onRegisterWrite`: both are left to
/// the generated default, which answers `Unimplemented`. Counts state pushes.
struct PartialEditorEvents {
    states: Rc<Cell<usize>>,
}

#[allow(refining_impl_trait)]
impl editor_events::Server for PartialEditorEvents {
    fn on_editor_state(self: Rc<Self>, _: editor_events::OnEditorStateParams, _: editor_events::OnEditorStateResults) -> Promise<(), capnp::Error> {
        self.states.set(self.states.get() + 1);
        Promise::ok(())
    }
    fn on_editor_closed(self: Rc<Self>, _: editor_events::OnEditorClosedParams, _: editor_events::OnEditorClosedResults) -> Promise<(), capnp::Error> {
        Promise::ok(())
    }
}

/// A subscriber whose callbacks keep failing is disconnected, so it reconnects
/// and subscribes again. One that only lacks the optional methods stays.
///
/// Waits in real time for the server's 15 s failure streak.
#[test]
fn a_subscriber_whose_editor_callbacks_keep_failing_is_disconnected() {
    run_local(|| async {
        let (addr, owner) = common::start_server_with_kernel_handle().await;
        let driver_client = connect_client(addr).await;
        let (driver, _) = driver_client.bind_kernel().await.unwrap();
        let context = create_context(&driver, "editor-failing-subscriber").await.unwrap();
        let player = driver_client.whoami().await.unwrap().principal_id;

        let failing_client = connect_client(addr).await;
        let (failing, _) = failing_client.bind_kernel().await.unwrap();
        failing.subscribe_editor(capnp_rpc::new_client(FailingEditorEvents)).await.unwrap();

        let partial_client = connect_client(addr).await;
        let (partial, _) = partial_client.bind_kernel().await.unwrap();
        let states = Rc::new(Cell::new(0));
        partial.subscribe_editor(capnp_rpc::new_client(PartialEditorEvents { states: states.clone() })).await.unwrap();

        // One `onEditorOpen`, one `onRegisterWrite`, then state pushes.
        let (session, _) = owner.kernel.editor_open_signaled(&[RC_PATH.to_string()], Some(kaijutsu_kernel::editor::EditorOpener {
            principal: player, performer: player, reviewer: None, context_id: context,
            session_id: kaijutsu_types::SessionId::new(),
        })).await.unwrap();
        let session = session.as_u64();
        driver.registers_put(&[reg_write(kaijutsu_types::editor::RegisterWriteKind::Yank, "line\n")]).await.unwrap();
        for _ in 0..2 {
            driver.editor_keys(session, "iA<Esc>").await.unwrap();
        }
        assert!(failing.list_contexts().await.is_ok(), "a short run of failures is tolerated");

        tokio::time::sleep(Duration::from_secs(16)).await;
        // The bridge skips a client's own register write. That is not a
        // delivery, so it must not end the run of failures.
        failing.registers_put(&[reg_write(kaijutsu_types::editor::RegisterWriteKind::Yank, "own\n")]).await.unwrap();
        driver.editor_keys(session, "iB<Esc>").await.unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while failing.list_contexts().await.is_ok() {
            assert!(std::time::Instant::now() < deadline, "a subscriber whose callbacks fail was never disconnected");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let seen = states.get();
        driver.editor_keys(session, "iC<Esc>").await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while states.get() == seen {
            assert!(std::time::Instant::now() < deadline, "the partial client stopped getting pushes");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(partial.list_contexts().await.is_ok(), "lacking an optional method is not a failure");
        owner.kernel.shutdown_runtime_worker().await.unwrap();
    });
}
