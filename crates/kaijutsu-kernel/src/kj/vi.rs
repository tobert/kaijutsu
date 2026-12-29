//! `kj vi` — drive the kernel-owned editor sessions over the kj surface.
//!
//! `open` resolves a path to its owning kernel block and starts a session;
//! `keys` feeds vim input and mirrors the edits onto the block; `insert`
//! splices text at the cursor without touching the vim mode — the paste path,
//! for text that should not be read as key notation; `state` reads the buffer;
//! `save`/`quit` are `ZZ`/`ZQ`. Clients render these same kernel sessions
//! (`docs/input.md`, "The vi editor and registers").

use clap::{Parser, Subcommand};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::editor::{EditorSessionId, EditorState};
use crate::mcp::Capability;

#[derive(Parser, Debug)]
#[command(
    name = "vi",
    about = "Drive kernel-owned vi editor sessions",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct EditorArgs {
    #[command(subcommand)]
    command: EditorCommand,
}

#[derive(Subcommand, Debug)]
enum EditorCommand {
    /// Open an editor on one or more paths, binding to the kernel block that
    /// owns each. Several paths make an argument list: `:n` and `:N` move
    /// through it. A path already in a session you opened joins that session.
    Open {
        /// Files or rc/config paths to edit (e.g. /work/notes/plan.md).
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Feed vim keys to a session (e.g. "iX<Esc>", "dw", "<C-w>"). Named keys
    /// are `<Esc> <CR> <BS> <Tab> <Space> <Del> <Left> <Right> <Up> <Down>
    /// <Home> <End> <PageUp> <PageDown>` and `<C-x>` chords; write a literal
    /// `<` as `<lt>`. An unknown `<...>` is skipped; an unterminated `<` drops the
    /// rest of the batch. A batch
    /// that submits a write (`:w`, `:w!`, `:wq`, `:x`, `ZZ`, …) needs the
    /// `editor` capability; plain edits and navigation don't. Each `:` line
    /// in a batch runs in order: `x:w<CR>:n<CR>dd` writes, moves to the next
    /// file of the argument list, and deletes a line there. Prints a status
    /// line, any editor diagnostic, and the number of characters yanked.
    /// `kj vi state` prints the buffer. In a local shell, `--json` includes the
    /// buffer in `text` and the batch's last yank in `yank` (null if none).
    Keys {
        /// Session handle from `kj vi open`.
        session: u64,
        /// Key sequence in vim notation; a literal `<` is `<lt>`.
        keys: String,
    },
    /// Splice text at the session's live cursor without changing vim mode.
    Insert {
        /// Session handle from `kj vi open`.
        session: u64,
        /// Text to splice at the cursor.
        text: String,
    },
    /// Print the session status, then a blank line and the buffer. The cursor
    /// is a 1-based line and character column.
    State {
        /// Session handle.
        session: u64,
    },
    /// Write the current file and checkpoint it on success (like `:w`).
    /// The session stays open. Needs the `editor` capability.
    Save {
        /// Session handle.
        session: u64,
    },
    /// Roll every file of the session back to its last checkpoint and close
    /// it (`ZQ`); a file another session shares, or a peer wrote since the
    /// checkpoint, is left as it is. Prints the files it closed and the ones
    /// it rolled back.
    Quit {
        /// Session handle.
        session: u64,
    },
    /// List open editor sessions: session, current path and its place in
    /// the argument list, the files with unsaved changes, mode, opener.
    List,
    /// Recover an argument list that a restart cut off. A session with an
    /// opener keeps a record of its list, index and cursors until it closes;
    /// the records that remain are the recoverable lists. With no argument,
    /// lists them newest first: number, recovery id, age, the character that
    /// opened it, and the files with the current one in brackets and a `+`
    /// after each file with unsaved changes. With a pick, reopens that list
    /// for you at the same file, restoring each file's cursor as it loads; a
    /// file with unsaved changes opens modified against the file on disk, and
    /// its swap is acknowledged when it loads. A path that no longer opens is
    /// dropped and named; a list with nothing left is refused and kept.
    Recover {
        /// The list to reopen: a number from the listing (digits only, and
        /// it must be in the listing), or a prefix of its recovery id as the
        /// listing shows it. An id of only digits is picked by its full id.
        /// Omit to list.
        pick: Option<String>,
        /// Delete the record named by `pick` instead of reopening it. No
        /// swap is touched.
        #[arg(long, requires = "pick")]
        discard: bool,
    },
    /// Print your vi text registers as the kernel holds them, one per line:
    /// name, shape (charwise, linewise or blockwise), and text with each
    /// line break shown as `^J`. Lists the unnamed register `""`, `"0`,
    /// `"1`-`"9`, `"-` and `"a`-`"z`; an empty register is left out. These
    /// are what `p` puts in a kernel vi session you type in. Read-only.
    /// `--json` prints an array of `{name, text, shape}`.
    Registers,
}

/// The capability `kj vi save` gates on. A write reached through
/// `kj vi keys` (`:w`, `ZZ`) is refused at the flush inside the kernel,
/// not by re-parsing keystrokes here. See [`Capability::Editor`] for why this
/// is a dedicated authority rather than a reuse of `Tool{builtin.file, edit}`.
fn write_cap() -> Capability {
    Capability::Editor
}

impl KjDispatcher {
    pub(crate) async fn dispatch_vi(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<EditorArgs>("vi", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        let kernel = self.kernel();
        // The opener keeps the invocation identity for `fg` and shell reads;
        // each later edit carries its own input actor below. A caller with no
        // joined context opens a session with no opener.
        let opener = caller.inv.context_id.map(|context_id| crate::editor::EditorOpener {
            principal: caller.inv.principal_id,
            performer: caller.inv.actor_id,
            reviewer: caller.inv.reviewer_id,
            context_id,
            session_id: caller.inv.session_id,
        });
        match parsed.command {
            EditorCommand::Open { paths } => {
                for p in &paths {
                    if let Some(hash) = crate::vfs::cas_object_at(std::path::Path::new(p))
                        && let Err(stop) = self.admit_cas_read(
                            caller,
                            Some(hash.as_str()),
                            crate::kernel_db::CasReadRoute::Shell,
                        )
                    {
                        return KjResult::Err(format!("kj vi open: {p}: {stop}"));
                    }
                }
                match kernel.editor_open_signaled(&paths, opener).await {
                    Ok((id, _)) if opener.is_none()
                        && kernel.editor_set_owner(id, &[caller.inv.principal_id, caller.inv.actor_id]).is_err() =>
                    {
                        KjResult::Err(format!("kj vi open: session {} vanished while opening", id.as_u64()))
                    }
                    Ok((id, st)) => KjResult::ok_with_data(
                        format!("opened editor {}", status_line(id, &st)),
                        st.to_json(id),
                    ),
                    Err(e) => KjResult::Err(format!("kj vi open: {e}")),
                }
            }
            EditorCommand::Recover { pick: None, .. } => match kernel.editor_recoveries(&[caller.inv.principal_id, caller.inv.actor_id]) {
                Ok(lists) => {
                    let line = crate::kernel::render_recoverable_lists(&lists);
                    let data = serde_json::to_value(&lists).expect("RecoverableList serializes");
                    KjResult::ok_with_data(line, data)
                }
                Err(e) => KjResult::Err(format!("kj vi recover: {e}")),
            },
            EditorCommand::Recover { pick: Some(pick), discard: true } => {
                match kernel.editor_recovery_discard(&pick, &[caller.inv.principal_id, caller.inv.actor_id]) {
                    Ok(list) => KjResult::ok_with_data(
                        format!(
                            "discarded recovery record {} ({}); no swap was touched",
                            list.short_id,
                            match &list.error {
                                Some(error) => format!("corrupt: {error}"),
                                None => list.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(" "),
                            }
                        ),
                        serde_json::to_value(&list).expect("RecoverableList serializes"),
                    ),
                    Err(e) => KjResult::Err(format!("kj vi recover: {e}")),
                }
            }
            EditorCommand::Recover { pick: Some(pick), discard: false } => {
                let Some(opener) = opener else {
                    return KjResult::Err(
                        "kj vi recover: no active context joined, so there is no opener to recover for".into(),
                    );
                };
                match kernel.editor_recover_signaled(&pick, opener).await {
                    Ok((id, st)) => KjResult::ok_with_data(
                        format!("recovered editor {}", status_line(id, &st)),
                        st.to_json(id),
                    ),
                    Err(e) => KjResult::Err(format!("kj vi recover: {e}")),
                }
            }
            EditorCommand::Keys { session, keys } => {
                let id = EditorSessionId::from_u64(session);
                // Compute the capability once (the same check `Save` denies
                // on) and carry it through; the kernel refuses a write intent
                // where its own state machine finds one. Reading `keys` here
                // cannot tell a write from inserted text.
                let can_write = self.require_cap(caller, write_cap(), "editor keys").is_ok();
                match kernel.editor_keys_checked(id, &keys, caller.inv.actor_id, can_write).await {
                    Ok(reply) => {
                        let st = reply.state;
                        // A dialect-level failure (bad `:cmd`, dirty-`:q` refusal,
                        // failed `:s`) rides the status line, not the error path.
                        let mut line = status_line(id, &st);
                        if let Some(y) = &reply.yank {
                            line.push_str(&format!(
                                "\nyanked {} chars; see `kj vi registers`",
                                y.text.chars().count()
                            ));
                        }
                        // The yank rides the structured result for a driver;
                        // nothing here writes a clipboard.
                        let mut data = st.to_json(id);
                        data["yank"] = match &reply.yank {
                            Some(y) => serde_json::json!({ "text": y.text, "linewise": y.linewise }),
                            None => serde_json::Value::Null,
                        };
                        KjResult::ok_with_data(line, data)
                    }
                    Err(e) => KjResult::Err(format!("kj vi keys: {e}")),
                }
            }
            EditorCommand::Insert { session, text } => {
                let id = EditorSessionId::from_u64(session);
                let cap_refusal = self
                    .require_cap(caller, write_cap(), "editor insert")
                    .err()
                    .map(|_| crate::editor::WRITE_CAPABILITY_REFUSED);
                match kernel.editor_insert_guarded(id, &text, caller.inv.actor_id, cap_refusal).await {
                    // A refusal (capability, `/config`, or open `:` line) surfaces
                    // clearly before mutating shared buffers.
                    Ok(st) => KjResult::ok_with_data(status_line(id, &st), st.to_json(id)),
                    Err(e) => KjResult::Err(format!("kj vi insert: {e}")),
                }
            }
            EditorCommand::State { session } => {
                let id = EditorSessionId::from_u64(session);
                match kernel.editor_state_for(id, caller.inv.actor_id) {
                    Ok(st) => KjResult::ok_with_data(
                        format!("{}\n\n{}", status_line(id, &st), st.text),
                        st.to_json(id),
                    ),
                    Err(e) => KjResult::Err(format!("kj vi state: {e}")),
                }
            }
            EditorCommand::Save { session } => {
                if let Err(denied) = self.require_cap(caller, write_cap(), "editor save") {
                    return denied;
                }
                let id = EditorSessionId::from_u64(session);
                if let Err(e) = kernel.require_editor_opener(id, caller.inv.actor_id) {
                    return KjResult::Err(format!("kj vi save: {e}"));
                }
                match kernel.editor_save(id).await {
                    Ok(st) => {
                        // A clean buffer can still hit W12 or a write refusal.
                        // A message can also be a successful board save or a
                        // recovery warning, so let the message report the result.
                        let verb = if st.message.is_none() && !st.dirty { "saved" } else { "save" };
                        KjResult::ok_with_data(format!("{verb}: {}", status_line(id, &st)), st.to_json(id))
                    }
                    Err(e) => KjResult::Err(format!("kj vi save: {e}")),
                }
            }
            EditorCommand::Quit { session } => {
                let id = EditorSessionId::from_u64(session);
                if let Err(e) = kernel.require_editor_opener(id, caller.inv.actor_id) {
                    return KjResult::Err(format!("kj vi quit: {e}"));
                }
                let quit = kernel.editor_close(id, caller.inv.actor_id).await;
                match quit {
                    Ok(report) => {
                        let rolled = if report.rolled_back.is_empty() {
                            "nothing to roll back".to_string()
                        } else {
                            format!("rolled back {}", report.rolled_back.join(", "))
                        };
                        let record = report
                            .recovery_error
                            .map(|e| format!("; {e}"))
                            .unwrap_or_default();
                        KjResult::ok(format!(
                            "session {session}: closed {}; {rolled}{record}",
                            report.loaded.join(", ")
                        ))
                    }
                    Err(e) => KjResult::Err(format!("kj vi quit: {e}")),
                }
            }
            EditorCommand::Registers => match kernel.registers_get(caller.inv.actor_id) {
                Ok(cells) => {
                    let line = if cells.is_empty() {
                        "no vi registers".to_string()
                    } else {
                        cells
                            .iter()
                            .map(|c| {
                                let shape = match c.shape {
                                    kaijutsu_editor::RegisterShape::Charwise => "charwise",
                                    kaijutsu_editor::RegisterShape::Linewise => "linewise",
                                    kaijutsu_editor::RegisterShape::Blockwise => "blockwise",
                                };
                                format!("\"{}  {shape}  {}", c.name, c.text.replace('\n', "^J"))
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    let data = serde_json::to_value(&cells).expect("RegisterText serializes");
                    KjResult::ok_with_data(line, data)
                }
                Err(e) => KjResult::Err(format!("kj vi registers: {e}")),
            },
            EditorCommand::List => {
                let sessions = kernel.editor_list_for(caller.inv.actor_id);
                let line = if sessions.is_empty() {
                    "no open editor sessions".to_string()
                } else {
                    sessions
                        .iter()
                        .map(|s| {
                            let modified = if s.dirty_files.is_empty() {
                                String::new()
                            } else {
                                format!(" [modified: {}]", s.dirty_files.join(", "))
                            };
                            let position =
                                kaijutsu_types::editor::arg_position_label(s.arg_index, s.arg_count)
                                    .map(|p| format!(" {p}"))
                                    .unwrap_or_default();
                            let opener = s
                                .opener
                                .as_deref()
                                .map(|o| format!(" (opener {o})"))
                                .unwrap_or_default();
                            format!(
                                "session {}: {}{position}{modified} {}{opener}",
                                s.session,
                                s.path,
                                mode_label_of(s.mode.as_deref()),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let data = serde_json::to_value(&sessions)
                    .expect("EditorSessionInfo serializes");
                KjResult::ok_with_data(line, data)
            }
        }
    }
}

/// Summarize the current editor state without replaying the buffer on each edit.
/// Report cursor coordinates in characters, matching `EditorState::cursor`.
fn status_line(id: EditorSessionId, st: &EditorState) -> String {
    let position = kaijutsu_types::editor::arg_position_label(st.arg_index, st.arg_count)
        .map(|p| format!(" {p}"))
        .unwrap_or_default();
    let (mut row, mut col) = (1, 1);
    for c in st.text.chars().take(st.cursor) {
        if c == '\n' {
            row += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    let mut line = format!(
        "session {} on {}{position}: {} mode{}, {} chars, cursor {row}:{col}",
        id.as_u64(),
        st.path,
        mode_label_of(st.mode.as_deref()),
        if st.dirty { ", modified" } else { "" },
        st.text.chars().count(),
    );
    if let Some(command) = &st.command_line {
        line.push_str(&format!(", command line {command:?}"));
    }
    if let Some(msg) = &st.message {
        line.push_str(&format!(" — {msg}"));
    }
    line
}

/// Shared mode-word formatting for anything carrying an `Option<String>` mode
/// (an [`EditorState`] or a listed [`crate::editor::EditorSessionInfo`]).
fn mode_label_of(mode: Option<&str>) -> &str {
    mode.map(str::trim)
        .map(|s| s.trim_matches('-').trim())
        .unwrap_or("NORMAL")
}

// Verb class: kj/effect.rs
impl Classify for EditorArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for EditorCommand {
    fn effect(&self) -> Effect {
        match self {
            EditorCommand::State { .. }
            | EditorCommand::List
            | EditorCommand::Registers
            | EditorCommand::Recover { pick: None, .. } => Effect::Read,
            // `open` allocates a kernel-owned session and signals it to the
            // opener's renderers — a side effect on kernel state, though it
            // writes no file.
            EditorCommand::Open { .. }
            | EditorCommand::Keys { .. }
            | EditorCommand::Insert { .. }
            | EditorCommand::Save { .. }
            | EditorCommand::Quit { .. }
            | EditorCommand::Recover { pick: Some(_), .. } => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use crate::kj::{KjCaller, KjDispatcher, KjResult};

    /// Unique rc path (parse_rc_path needs SXX-name form), avoiding the seeded tree.
    const P: &str = "/config/rc/editortest/create/S00-foo.kai";

    /// A caller backed by a live root character row so `/config` edits meet
    /// the real `config_writes_for` rule instead of a non-root anonymous UUID.
    fn root_editor_caller(d: &KjDispatcher) -> KjCaller {
        let c = test_caller();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            principal_id: c.inv.actor_id,
            name: format!("vi-root-{}", c.inv.actor_id.short()),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root: true,
            root_ctx: None,
            rc_dir: Some("person".into()),
            console_ctx: None,
            mcp_hub_ctx: None,
        }).unwrap();
        c
    }

    fn session_of(r: &KjResult) -> u64 {
        match r {
            KjResult::Ok { data: Some(d), .. } => d
                .get("session")
                .and_then(|v| v.as_u64())
                .expect("session id in data"),
            other => panic!("expected ok-with-data, got {other:?}"),
        }
    }

    async fn read_rc(d: &KjDispatcher, path: &str) -> Option<String> {
        use crate::vfs::VfsOps as _;
        let bytes = d
            .kernel()
            .vfs()
            .read_all(std::path::Path::new(path))
            .await
            .ok()?;
        String::from_utf8(bytes).ok()
    }

    /// `kj vi keys` carries a batch's yank in its structured result, `null`
    /// when the batch yanked nothing.
    #[tokio::test]
    async fn kj_vi_keys_reports_the_yank_in_the_structured_result() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c).await;
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &c).await);

        let yanked = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("yy")], &c).await;
        match yanked {
            KjResult::Ok { message, data: Some(dd), .. } => {
                assert!(message.ends_with("\nyanked 6 chars; see `kj vi registers`"), "{message}");
                assert!(!message.contains("hello"), "the summary does not replay the yank: {message}");
                assert_eq!(dd["yank"]["text"], "hello\n");
                assert_eq!(dd["yank"]["linewise"], true);
            }
            other => panic!("expected keys data, got {other:?}"),
        }
        let moved = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("l")], &c).await;
        match moved {
            KjResult::Ok { data: Some(dd), .. } => assert!(dd["yank"].is_null()),
            other => panic!("expected keys data, got {other:?}"),
        }
    }

    /// The command reports edits without replaying the buffer. Cursor
    /// offsets count characters, not UTF-8 bytes.
    #[tokio::test]
    async fn kj_vi_prints_the_status_and_only_state_prints_the_buffer() {
        let d = test_dispatcher_rc().await;
        let c = root_editor_caller(&d);
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("één\ntwo")], &c).await;
        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);
        assert_eq!(opened.message(), format!("opened editor session {id} on {P}: NORMAL mode, 7 chars, cursor 1:1"));
        let keyed = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("jliX<Esc>")], &c).await;
        let status = format!("session {id} on {P}: NORMAL mode, modified, 8 chars, cursor 2:2");
        assert_eq!(keyed.message(), status);
        let state = d.dispatch(&[s("vi"), s("state"), id.to_string()], &c).await;
        assert_eq!(state.message(), format!("{status}\n\néén\ntXwo"));
        match state {
            KjResult::Ok { data: Some(data), .. } => {
                assert_eq!(data["cursor"], 5);
                assert_eq!(data["text"], "één\ntXwo");
            }
            other => panic!("expected state data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn kj_vi_save_reports_a_dirty_flush_failure_without_claiming_success() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let path = "/work/notes/plan.md";
        let disk = dir.path().join("plan.md");
        std::fs::write(&disk, "draft").unwrap();
        assert!(d.kernel().mount("/work/notes", crate::vfs::LocalBackend::read_only(dir.path())).await);
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(path)], &c).await).to_string();
        d.dispatch(&[s("vi"), s("keys"), id.clone(), s("iX<Esc>")], &c).await;
        let result = d.dispatch(&[s("vi"), s("save"), id], &c).await;
        let KjResult::Ok { message, data: Some(data), .. } = result else { panic!("expected editor status: {result:?}") };
        assert_eq!(data["dirty"], true);
        assert_eq!(data["text"], "Xdraft");
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "draft");
        assert!(message.contains("E212"), "{message}");
        assert!(!message.contains("saved"), "failed write must not report success: {message}");
    }

    #[tokio::test]
    async fn kj_vi_save_reports_a_clean_conflict_without_claiming_success() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let dir = tempfile::tempdir().unwrap();
        let path = "/work/notes/plan.md";
        let disk = dir.path().join("plan.md");
        std::fs::write(&disk, "draft").unwrap();
        assert!(d.kernel().mount("/work/notes", crate::vfs::LocalBackend::new(dir.path())).await);
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(path)], &c).await).to_string();
        d.dispatch(&[s("vi"), s("keys"), id.clone(), s("iX<Esc>")], &c).await;
        let saved = d.dispatch(&[s("vi"), s("save"), id.clone()], &c).await;
        assert!(saved.message().starts_with("saved: "), "{saved:?}");
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "Xdraft");

        std::fs::remove_file(&disk).unwrap();
        let result = d.dispatch(&[s("vi"), s("save"), id], &c).await;
        let KjResult::Ok { message, data: Some(data), .. } = result else { panic!("expected editor status: {result:?}") };
        assert_eq!(data["dirty"], false);
        assert_eq!(data["text"], "Xdraft");
        assert!(!disk.exists());
        assert!(message.contains("W12"), "{message}");
        assert!(!message.contains("saved"), "a clean buffer can still fail to save: {message}");
    }

    #[tokio::test]
    async fn kj_vi_help_describes_text_output() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        for (leaf, phrase) in [
            ("open", "/work/notes/plan.md"),
            ("keys", "batch's last yank"),
            ("state", "blank line and the buffer"),
            ("save", "checkpoint it on success"),
            ("registers", "--json"),
        ] {
            let help = d.dispatch(&[s("vi"), s(leaf), s("--help")], &c).await;
            assert!(matches!(help, KjResult::Ok { .. }), "{help:?}");
            let text = help.message().split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(text.contains(phrase), "kj vi {leaf} --help: {text}");
        }
    }

    /// `kj vi registers` shows the caller's registers as the kernel holds
    /// them, as text and as an array of cells, and never another caller's.
    #[tokio::test]
    async fn kj_vi_registers_shows_the_callers_kernel_copy() {
        let d = test_dispatcher_rc().await;
        let c = root_editor_caller(&d);
        let s = |v: &str| v.to_string();
        let empty = d.dispatch(&[s("vi"), s("registers")], &c).await;
        match &empty {
            KjResult::Ok { data: Some(dd), .. } => assert_eq!(dd, &serde_json::json!([])),
            other => panic!("expected registers data, got {other:?}"),
        }
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("one\ntwo")], &c).await;
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &c).await);
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("yyjdd")], &c).await;

        match d.dispatch(&[s("vi"), s("registers")], &c).await {
            KjResult::Ok { message, data: Some(dd), .. } => {
                assert_eq!(
                    dd,
                    serde_json::json!([
                        {"name": "\"", "text": "two\n", "shape": "linewise"},
                        {"name": "0", "text": "one\n", "shape": "linewise"},
                        {"name": "1", "text": "two\n", "shape": "linewise"},
                    ])
                );
                assert_eq!(message, "\"\"  linewise  two^J\n\"0  linewise  one^J\n\"1  linewise  two^J");
            }
            other => panic!("expected registers data, got {other:?}"),
        }
        match d.dispatch(&[s("vi"), s("registers")], &test_caller()).await {
            KjResult::Ok { data: Some(dd), .. } => assert_eq!(dd, serde_json::json!([]), "another caller has none"),
            other => panic!("expected registers data, got {other:?}"),
        }
    }

    /// `open` → `keys` → `:w` changes the *actual* rc file (read back through
    /// the VFS, proving editor → block → disk), and `quit` leaves it at the last
    /// save. The caller is a person: `/config` is read-only to every other
    /// character (`vfs::config_writes`).
    #[tokio::test]
    async fn kj_editor_edits_the_rc_doc_and_quit_rolls_back() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            root: true,
            ..character_row(c.inv.principal_id, "vi-person")
        }).unwrap();
        let s = |v: &str| v.to_string();

        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c)
            .await;

        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);

        // Type "X" at the start; the edit mirrors onto the owning block, but
        // only `:w`/`:wq`/`ZZ` reach disk.
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &c)
            .await;
        assert_eq!(
            read_rc(&d, P).await.as_deref(),
            Some("hello"),
            "a plain edit alone must not reach disk"
        );

        // State reports the live buffer + dirty.
        let st = d
            .dispatch(&[s("vi"), s("state"), id.to_string()], &c)
            .await;
        match st {
            KjResult::Ok { data: Some(dd), .. } => {
                assert_eq!(dd["text"], "Xhello");
                assert_eq!(dd["dirty"], true);
            }
            other => panic!("expected state data, got {other:?}"),
        }

        // `:w` flushes the edit to the rc doc on disk-of-record.
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s(":w<CR>")], &c)
            .await;
        assert_eq!(
            read_rc(&d, P).await.as_deref(),
            Some("Xhello"),
            "kj vi keys ':w' must flush the edit to the owning rc doc"
        );

        // A further, unsaved edit; ZQ rolls the block back to the last save.
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iY<Esc>")], &c)
            .await;
        d.dispatch(&[s("vi"), s("quit"), id.to_string()], &c)
            .await;
        assert_eq!(
            read_rc(&d, P).await.as_deref(),
            Some("Xhello"),
            "kj vi quit must roll the rc doc back to the last save"
        );
    }

    /// The argument list through the model door: `open` takes two paths,
    /// `keys` moves, `list` names the dirty hidden file, and `quit` names
    /// what it closed and what it rolled back.
    #[tokio::test]
    async fn kj_vi_drives_an_argument_list_and_reports_what_quit_did() {
        let d = test_dispatcher_rc().await;
        let c = root_editor_caller(&d);
        let s = |v: &str| v.to_string();
        const P2: &str = "/config/rc/editortest/create/S01-bar.kai";
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c).await;
        d.dispatch(&[s("rc"), s("add"), s(P2), s("--content"), s("world")], &c).await;

        let opened = d.dispatch(&[s("vi"), s("open"), s(P), s(P2)], &c).await;
        let id = session_of(&opened);
        let KjResult::Ok { message, data: Some(dd), .. } = &opened else { panic!("{opened:?}") };
        assert!(message.contains("(1 of 2)"), "{message}");
        assert_eq!((dd["path"].as_str(), dd["arg_count"].as_u64()), (Some(P), Some(2)));

        let moved = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("x:n!<CR>")], &c).await;
        let KjResult::Ok { data: Some(dd), .. } = &moved else { panic!("{moved:?}") };
        assert_eq!(dd["path"], P2);

        let listed = d.dispatch(&[s("vi"), s("list")], &c).await;
        let KjResult::Ok { message, data: Some(dd), .. } = &listed else { panic!("{listed:?}") };
        assert_eq!(dd[0]["dirty_files"], serde_json::json!([P]), "{dd}");
        assert_eq!(dd[0]["dirty"], true, "a dirty hidden file makes the session dirty");
        assert!(message.contains(&format!("[modified: {P}]")), "{message}");

        let quit = d.dispatch(&[s("vi"), s("quit"), id.to_string()], &c).await;
        let KjResult::Ok { message, .. } = &quit else { panic!("{quit:?}") };
        assert!(message.contains(&format!("closed {P}, {P2}")), "{message}");
        assert!(message.contains(&format!("rolled back {P}")), "{message}");

        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);
        let quit = d.dispatch(&[s("vi"), s("quit"), id.to_string()], &c).await;
        let KjResult::Ok { message, .. } = &quit else { panic!("{quit:?}") };
        assert!(message.contains("nothing to roll back"), "{message}");
    }

    /// A record a restart left, written the way a session writes it: the
    /// list `P P2` at index 1 with a cursor on `P2`'s second line.
    fn leave_a_record(d: &KjDispatcher, p2: &str, owner: kaijutsu_types::PrincipalId) -> crate::kernel_db::RecoveryId {
        use crate::kernel_db::{RecoveryFile, RecoveryId};
        let id = RecoveryId::new();
        let file = |path: &str, visited, line, col| RecoveryFile {
            path: path.to_string(),
            visited,
            cursor_line: line,
            cursor_col: col,
        };
        d.kernel_db()
            .lock()
            .write_editor_recovery(
                id,
                owner,
                kaijutsu_types::ContextId::new(),
                1,
                &[file(P, true, 0, 0), file(p2, true, 1, 2)],
            )
            .unwrap();
        id
    }

    /// `kj vi recover` lists, reopens and discards, with the `kj vi list`
    /// shapes: an array of objects with full ids and 0-based indexes.
    #[tokio::test]
    async fn kj_vi_recover_lists_reopens_and_discards() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        const P2: &str = "/config/rc/editortest/create/S01-bar.kai";
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello\nthere")], &c).await;
        d.dispatch(&[s("rc"), s("add"), s(P2), s("--content"), s("one\ntwo\nthree")], &c).await;

        let none = d.dispatch(&[s("vi"), s("recover")], &c).await;
        let KjResult::Ok { message, data: Some(dd), .. } = &none else { panic!("{none:?}") };
        assert_eq!((message.as_str(), dd), ("no recoverable vi lists", &serde_json::json!([])));

        let record = leave_a_record(&d, P2, c.inv.principal_id);
        let listed = d.dispatch(&[s("vi"), s("recover")], &c).await;
        let KjResult::Ok { message, data: Some(dd), .. } = &listed else { panic!("{listed:?}") };
        assert!(message.starts_with(&format!("1  {}  ", record.short())), "{message}");
        let owner = d.kernel_db().lock().name_for(c.inv.principal_id);
        assert!(message.ends_with(&format!("{owner}  {P} [{P2}]")), "{message}");
        assert_eq!(dd[0]["recovery_id"], record.to_hex());
        assert_eq!((dd[0]["pick"].as_u64(), dd[0]["arg_index"].as_u64(), dd[0]["arg_count"].as_u64()), (Some(1), Some(1), Some(2)));
        assert_eq!(dd[0]["path"], P2);
        assert_eq!(dd[0]["opener_name"], owner.as_str());
        assert_eq!(dd[0]["dirty"], false);

        // Reopen by a prefix of the recovery id: same list, same index, the
        // second file's cursor restored.
        let opened = d.dispatch(&[s("vi"), s("recover"), record.to_hex()], &c).await;
        let KjResult::Ok { message, data: Some(dd), .. } = &opened else { panic!("{opened:?}") };
        assert!(message.starts_with("recovered editor session"), "{message}");
        assert!(message.contains("(2 of 2)"), "{message}");
        assert_eq!((dd["path"].as_str(), dd["text"].as_str(), dd["cursor"].as_u64()), (Some(P2), Some("one\ntwo\nthree"), Some(6)));
        let after = d.dispatch(&[s("vi"), s("recover")], &c).await;
        let KjResult::Ok { data: Some(dd), .. } = &after else { panic!("{after:?}") };
        assert_eq!(dd, &serde_json::json!([]), "the reopened record is replaced by the live session's own");

        let bad = d.dispatch(&[s("vi"), s("recover"), s("1")], &c).await;
        assert!(!bad.is_ok(), "nothing left to pick: {bad:?}");
        assert!(bad.message().contains("no recoverable vi lists"), "{}", bad.message());
    }

    #[tokio::test]
    async fn kj_vi_recover_discard_removes_the_record_and_needs_a_pick() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let record = leave_a_record(&d, "/config/rc/editortest/create/S01-bar.kai", c.inv.principal_id);

        // Another caller sees none of it and cannot discard it.
        let stranger = test_caller();
        let none = d.dispatch(&[s("vi"), s("recover")], &stranger).await;
        assert_eq!(none.message(), "no recoverable vi lists");
        let refused = d.dispatch(&[s("vi"), s("recover"), s("--discard"), s("1")], &stranger).await;
        assert!(!refused.is_ok(), "{refused:?}");
        assert_eq!(d.kernel_db().lock().list_editor_recoveries().unwrap().len(), 1, "the record stays");

        let no_pick = d.dispatch(&[s("vi"), s("recover"), s("--discard")], &c).await;
        assert!(!no_pick.is_ok(), "--discard names a record: {no_pick:?}");
        assert_eq!(d.kernel_db().lock().list_editor_recoveries().unwrap().len(), 1);

        let unknown = d.dispatch(&[s("vi"), s("recover"), s("--discard"), s("zzzz")], &c).await;
        assert!(unknown.message().contains("\"zzzz\""), "{}", unknown.message());

        let done = d.dispatch(&[s("vi"), s("recover"), s("--discard"), s("1")], &c).await;
        let KjResult::Ok { message, data: Some(dd), .. } = &done else { panic!("{done:?}") };
        assert!(message.contains(&record.short()) && message.contains("no swap was touched"), "{message}");
        assert_eq!(dd["recovery_id"], record.to_hex());
        assert!(d.kernel_db().lock().list_editor_recoveries().unwrap().is_empty());
    }

    /// `kj vi insert` is the paste path: it lands text at the cursor and
    /// leaves the vim mode exactly as it was. Discriminates against `keys`
    /// with the same text, which would type it as vim input — landing "iX"
    /// in the buffer verbatim and stranding the session in INSERT mode —
    /// rather than splicing "iX" at the cursor and staying in NORMAL.
    #[tokio::test]
    async fn kj_editor_insert_lands_text_at_cursor_and_keeps_normal_mode() {
        let d = test_dispatcher_rc().await;
        let c = root_editor_caller(&d);
        let s = |v: &str| v.to_string();

        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("ab")], &c)
            .await;
        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);

        let inserted = d
            .dispatch(&[s("vi"), s("insert"), id.to_string(), s("iX")], &c)
            .await;
        match inserted {
            KjResult::Ok { data: Some(dd), .. } => {
                assert_eq!(
                    dd["text"], "iXab",
                    "insert splices the literal text at the cursor, unlike `keys`"
                );
                assert_eq!(
                    dd["mode"],
                    serde_json::Value::Null,
                    "insert must not enter INSERT mode the way `keys iX` would"
                );
                assert_eq!(dd["dirty"], true);
            }
            other => panic!("expected ok-with-data, got {other:?}"),
        }
    }

    /// Only the session's opener can type into it: another principal's
    /// `kj vi keys` and `kj vi insert` are refused with the buffer untouched,
    /// while the opener's own input is attributed to the opener.
    #[tokio::test]
    async fn kj_editor_input_is_the_openers_alone() {
        use kaijutsu_types::PrincipalId;

        let d = test_dispatcher_rc().await;
        let opener = root_editor_caller(&d);
        let intruder = opener.clone().with_actor(PrincipalId::new(), opener.inv.reviewer_id);
        let s = |v: &str| v.to_string();

        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &opener)
            .await;
        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &opener).await;
        let id = session_of(&opened);
        let target = crate::editor::resolve_editor_target(P, d.kernel().file_cache())
            .await
            .expect("opened editor target");
        let text = || {
            d.block_store()
                .get(target.context_id)
                .expect("editor document")
                .doc
                .block_text(&target.block_id)
                .expect("editor block")
        };

        let refused_keys = d
            .dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &intruder)
            .await;
        match &refused_keys {
            KjResult::Err(e) => assert!(
                e.contains(&format!("session {id}")) && e.contains("only its opener"),
                "{e}"
            ),
            other => panic!("keys from a second principal must be refused: {other:?}"),
        }
        let refused_insert = d
            .dispatch(&[s("vi"), s("insert"), id.to_string(), s("paste")], &intruder)
            .await;
        match &refused_insert {
            KjResult::Err(e) => assert!(e.contains("only its opener"), "{e}"),
            other => panic!("insert from a second principal must be refused: {other:?}"),
        }
        assert_eq!(text(), "hello", "refused input leaves the buffer unchanged");

        let keyed = d
            .dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &opener)
            .await;
        assert!(matches!(keyed, KjResult::Ok { .. }), "keys failed: {keyed:?}");
        assert_eq!(text(), "Xhello", "keys must change the block");
        assert_eq!(
            d.block_store().get(target.context_id).expect("editor document").doc.principal_id(),
            opener.inv.actor_id,
            "the opener's input is attributed to the opener"
        );

        let pasted = d
            .dispatch(&[s("vi"), s("insert"), id.to_string(), s("paste")], &opener)
            .await;
        assert!(matches!(pasted, KjResult::Ok { .. }), "paste failed: {pasted:?}");
        assert!(text().contains("paste"), "paste must change the block: {}", text());

        let quit = d.dispatch(&[s("vi"), s("quit"), id.to_string()], &opener).await;
        assert!(matches!(quit, KjResult::Ok { .. }), "quit failed: {quit:?}");
        assert_eq!(text(), "hello", "quit must restore the original block");
    }

    /// A stranger can neither flush nor roll back someone else's buffer.
    #[tokio::test]
    async fn kj_vi_save_and_quit_refuse_a_stranger() {
        use kaijutsu_types::PrincipalId;
        let d = test_dispatcher_rc().await;
        let opener = root_editor_caller(&d);
        let stranger = opener.clone().with_actor(PrincipalId::new(), None);
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &opener).await;
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &opener).await);
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &opener).await;

        for verb in ["save", "quit"] {
            match d.dispatch(&[s("vi"), s(verb), id.to_string()], &stranger).await {
                KjResult::Err(e) => assert!(e.contains("only its opener"), "{verb}: {e}"),
                other => panic!("{verb} from a stranger must be refused: {other:?}"),
            }
        }
        let st = d.kernel().editor_state(crate::editor::EditorSessionId::from_u64(id)).expect("the session survives");
        assert_eq!(st.text, "Xhello", "the stranger's quit rolled nothing back");
        assert!(st.dirty, "the stranger's save checkpointed nothing");
        let quit = d.dispatch(&[s("vi"), s("quit"), id.to_string()], &opener).await;
        assert!(matches!(quit, KjResult::Ok { .. }), "the opener can quit: {quit:?}");
    }

    /// `kj vi state` and `kj vi list` show a session only to its typists: a
    /// stranger can neither read its text nor learn its path.
    #[tokio::test]
    async fn kj_vi_state_and_list_show_a_session_only_to_its_typists() {
        use kaijutsu_types::PrincipalId;
        let d = test_dispatcher_rc().await;
        let opener = test_caller();
        let stranger = opener.clone().with_actor(PrincipalId::new(), None);
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("secret text")], &opener).await;
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &opener).await);

        match d.dispatch(&[s("vi"), s("state"), id.to_string()], &stranger).await {
            KjResult::Err(e) => assert!(e.contains("only its opener") && !e.contains("secret"), "{e}"),
            other => panic!("a stranger must not read the session: {other:?}"),
        }
        match d.dispatch(&[s("vi"), s("list")], &stranger).await {
            KjResult::Ok { message, data, .. } => {
                assert!(!message.contains(P), "a stranger's list names no one else's file: {message}");
                assert!(data.is_none_or(|v| !v.to_string().contains(P)), "nor does its data");
            }
            other => panic!("list: {other:?}"),
        }
        let st = d.dispatch(&[s("vi"), s("state"), id.to_string()], &opener).await;
        assert!(matches!(st, KjResult::Ok { .. }), "the opener reads its own session: {st:?}");
        match d.dispatch(&[s("vi"), s("list")], &opener).await {
            KjResult::Ok { message, .. } => assert!(message.contains(P), "the opener's list has it: {message}"),
            other => panic!("list: {other:?}"),
        }
    }

    /// A caller with no joined context opens a session with no opener; the
    /// caller still types into it and a stranger does not.
    #[tokio::test]
    async fn kj_vi_open_without_a_context_belongs_to_its_caller() {
        use kaijutsu_types::PrincipalId;
        let d = test_dispatcher_rc().await;
        let mut caller = root_editor_caller(&d);
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &caller).await;
        caller.inv.context_id = None;
        let stranger = caller.clone().with_actor(PrincipalId::new(), None);
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &caller).await);

        let refused = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iS<Esc>")], &stranger).await;
        assert!(matches!(refused, KjResult::Err(_)), "a stranger is refused: {refused:?}");
        let keyed = d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &caller).await;
        assert!(matches!(keyed, KjResult::Ok { .. }), "the opener types into its own session: {keyed:?}");
    }

    /// A `:r !cmd` line from the opener changes nothing and says it is not an
    /// editor command.
    #[tokio::test]
    async fn kj_vi_keys_colon_r_bang_is_not_an_editor_command() {
        let d = test_dispatcher_rc().await;
        let opener = test_caller();
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &opener).await;
        let id = session_of(&d.dispatch(&[s("vi"), s("open"), s(P)], &opener).await);
        let r = d
            .dispatch(&[s("vi"), s("keys"), id.to_string(), s(":r !echo pwned<CR>")], &opener)
            .await;
        match r {
            KjResult::Ok { message, data: Some(dd), .. } => {
                assert!(message.contains("Not an editor command"), "{message}");
                assert_eq!(dd["text"], "hello", "the block is unchanged");
            }
            other => panic!("expected ok-with-data, got {other:?}"),
        }
    }

    /// `kj vi insert` refuses while the `:` command line is open — the
    /// buffer is left unchanged and the reason rides the status message, not
    /// a hard error.
    #[tokio::test]
    async fn kj_editor_insert_refuses_while_command_line_is_open() {
        let d = test_dispatcher_rc().await;
        let c = root_editor_caller(&d);
        let s = |v: &str| v.to_string();

        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("ab")], &c)
            .await;
        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);

        // Open the ':' bar without submitting.
        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s(":")], &c)
            .await;

        let inserted = d
            .dispatch(
                &[s("vi"), s("insert"), id.to_string(), s("PASTE")],
                &c,
            )
            .await;
        match inserted {
            KjResult::Ok { data: Some(dd), .. } => {
                assert_eq!(dd["text"], "ab", "the buffer is untouched while ':' is open");
                assert!(
                    dd["message"].as_str().is_some(),
                    "the refusal must report on the status message, got: {dd:?}"
                );
            }
            other => panic!("expected ok-with-data, got {other:?}"),
        }
    }

    /// An open session shows up in `kj vi list` with its session id and path.
    #[tokio::test]
    async fn kj_editor_list_reports_the_open_session() {
        let d = test_dispatcher_rc().await;
        let c = test_caller();
        let s = |v: &str| v.to_string();

        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c)
            .await;
        let opened = d.dispatch(&[s("vi"), s("open"), s(P)], &c).await;
        let id = session_of(&opened);

        let listed = d.dispatch(&[s("vi"), s("list")], &c).await;
        match listed {
            KjResult::Ok { data: Some(dd), .. } => {
                let arr = dd.as_array().expect("list data is a JSON array");
                assert_eq!(arr.len(), 1, "one open session");
                assert_eq!(arr[0]["path"], P);
                assert_eq!(arr[0]["session"], id);
            }
            other => panic!("expected ok-with-data, got {other:?}"),
        }
    }

    // ── capability gate ───────────────────────────────────────────────────

    /// A second rc path for the capability tests, seeded by a privileged
    /// caller and then driven by an unprivileged, editor-capability-less
    /// caller.
    const P2: &str = "/config/rc/editorcaptest/create/S00-foo.kai";

    /// Bind a fresh, unprivileged context and return a caller for it. The
    /// broad test loadout `register_context` seeds leaves out `editor`, which
    /// `*` does not imply.
    async fn uncapable_caller(d: &KjDispatcher) -> (kaijutsu_types::ContextId, KjCaller) {
        let ctx = register_context(d, None, None, kaijutsu_types::PrincipalId::system());
        let caller = performer_caller(d, ctx);
        (ctx, caller)
    }

    /// Grant `Capability::Editor` on `ctx`, writing straight through
    /// `KernelDb`, which `require_cap` reads: this harness never gives the
    /// broker a KernelDb handle, so `broker().set_binding()` would persist
    /// nothing here.
    fn grant_editor(d: &KjDispatcher, ctx: kaijutsu_types::ContextId) {
        let mut db = d.kernel_db().lock();
        let mut binding = db.get_context_binding(ctx).unwrap().unwrap_or_default();
        binding.grant(crate::mcp::Capability::Editor);
        db.upsert_context_binding(ctx, &binding).unwrap();
    }

    #[tokio::test]
    async fn save_denied_without_editor_capability_while_open_and_edits_pass() {
        let d = test_dispatcher_rc().await;
        let admin = test_caller();
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P2), s("--content"), s("hello")], &admin)
            .await;

        let (_ctx, caller) = uncapable_caller(&d).await;

        // Opening is ungated — no capability required at all.
        let opened = d.dispatch(&[s("vi"), s("open"), s(P2)], &caller).await;
        let id = session_of(&opened);

        // Editing a shared buffer without `Capability::Editor` is refused
        // before mutating the buffer.
        let edited = d
            .dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &caller)
            .await;
        assert!(
            matches!(&edited, KjResult::Err(m) if m.contains("capability")),
            "edit without editor capability must refuse before mutating buffer: {edited:?}"
        );

        // `kj vi save` is denied the same way.
        let denied_save = d
            .dispatch(&[s("vi"), s("save"), id.to_string()], &caller)
            .await;
        assert!(
            matches!(denied_save, KjResult::Err(_)),
            "save must be denied without the editor capability: {denied_save:?}"
        );
    }

    #[tokio::test]
    async fn keys_write_and_save_succeed_with_editor_capability() {
        let d = test_dispatcher_rc().await;
        let admin = test_caller();
        let s = |v: &str| v.to_string();
        d.dispatch(&[s("rc"), s("add"), s(P2), s("--content"), s("hello")], &admin)
            .await;

        let (ctx, caller) = uncapable_caller(&d).await;
        grant_editor(&d, ctx);

        let opened = d.dispatch(&[s("vi"), s("open"), s(P2)], &caller).await;
        let id = session_of(&opened);

        let saved = d
            .dispatch(&[s("vi"), s("save"), id.to_string()], &caller)
            .await;
        assert!(!matches!(saved, KjResult::Err(_)), "save should succeed: {saved:?}");

        d.dispatch(&[s("vi"), s("keys"), id.to_string(), s("iX<Esc>")], &caller)
            .await;
        let written = d
            .dispatch(&[s("vi"), s("keys"), id.to_string(), s(":w<CR>")], &caller)
            .await;
        assert!(
            !matches!(written, KjResult::Err(_)),
            "`:w` should succeed with the editor capability: {written:?}"
        );
    }

    /// A session opened as `real/sub/../../name` keeps that spelling. Swapping
    /// `real` for a link afterwards must not steer its write anywhere else,
    /// whether `vi` or `kj vi` opened it from a shell with no `exec`.
    #[tokio::test]
    async fn a_session_path_with_dotdot_cannot_be_redirected_by_a_link() {
        use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
        use crate::vfs::backends::{AuthorityGuard, LocalBackend};
        use crate::vfs::VfsOps as _;
        use std::os::unix::fs::symlink;
        use std::path::Path;

        let mut redirected = Vec::new();
        for opener in ["vi", "kj vi open"] {
            for name in ["authority.toml", "config-writes.toml", "plain.txt"] {
                let case = format!("{opener} {name}");
                // The rc tree sits inside the mount, so the guard judges it.
                let work = tempfile::tempdir().unwrap();
                let outside = tempfile::tempdir().unwrap();
                let rc = work.path().join("rc");
                std::fs::create_dir_all(rc.join("claude/create")).unwrap();
                std::fs::create_dir_all(work.path().join("real/sub")).unwrap();
                std::fs::create_dir_all(outside.path().join("deep")).unwrap();
                let (link_to, target) = if name == "plain.txt" {
                    (outside.path().join("deep"), outside.path().join(name))
                } else {
                    (rc.join("claude/create"), rc.join("claude").join(name))
                };
                std::fs::write(&target, "guarded\n").unwrap();
                std::fs::write(work.path().join(name), "mine\n").unwrap();

                let d = std::sync::Arc::new(test_dispatcher().await);
                d.set_self_arc();
                d.kernel().mount("/work", AuthorityGuard::new(LocalBackend::new(work.path()), &rc)).await;
                assert!(d.kernel().vfs().read_all(Path::new("/work/rc/claude/authority.toml")).await.is_err());

                let principal = kaijutsu_types::PrincipalId::new();
                let ctx = register_context(&d, Some("redirect"), None, principal);
                grant_editor(&d, ctx);
                // The loadout is spent by the context's performer.
                performer_caller_as(&d, ctx, principal);
                let identity = ShellIdentity { requester: principal, performer: principal, reviewer: None,
                    context: ctx, session: kaijutsu_types::SessionId::new() };
                let shell = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
                    &d, "redirect", identity, ShellPolicy::Agent, ShellCwd::Context, None,
                    std::sync::Arc::new(crate::runtime::synthesis::NoopBlockSource),
                ).await.unwrap();
                let run = async |code: String| {
                    shell.execute_with_options(&code, kaish_kernel::ExecuteOptions::default()).await.unwrap()
                };

                let opened = run(format!("{opener} '/work/real/sub/../../{name}'")).await;
                assert!(opened.ok(), "{case}: {}", opened.err);
                let sessions = d.kernel().editor_list_for(principal);
                let id = sessions.first().unwrap_or_else(|| panic!("{case}: no session")).session;
                let wrote = run(format!("kj vi keys '{id}' 'ione<Esc>:w<CR>'")).await;
                assert!(wrote.ok(), "{case}: {}", wrote.err);
                assert_eq!(std::fs::read_to_string(work.path().join(name)).unwrap(), "onemine\n", "{case}");

                std::fs::remove_dir(work.path().join("real/sub")).unwrap();
                std::fs::remove_dir(work.path().join("real")).unwrap();
                symlink(&link_to, work.path().join("real")).unwrap();
                run(format!("kj vi keys '{id}' 'itwo<Esc>:w<CR>'")).await;

                if std::fs::read_to_string(&target).unwrap() != "guarded\n" {
                    redirected.push(case);
                }
            }
        }
        assert!(redirected.is_empty(), "the write reached the guarded file: {redirected:?}");
    }

    /// A dispatcher with a plain `MemoryBackend` mount — an ordinary
    /// file-backed session, with the edit/flush separation (`iX<Esc>` mirrors
    /// onto the block; only `:w` reaches "disk") the capability gate needs to
    /// prove it refuses.
    async fn test_dispatcher_with_mem() -> KjDispatcher {
        use crate::vfs::backends::MemoryBackend;
        let d = test_dispatcher().await;
        d.kernel().mount("/mem", MemoryBackend::new()).await;
        d
    }

    /// `kj vi keys` refuses a write intent at the flush, not by
    /// pre-parsing the key text: `iX<Esc>:w<CR>` is one batch, the edit
    /// mirrors onto the block same as always (that's the buffer, not the
    /// file), and only the write half is refused — disk is untouched, the
    /// buffer stays dirty, and the status message names the missing
    /// capability. Falsify by forcing `can_write = true` in the `Keys`
    /// dispatch arm.
    #[tokio::test]
    async fn keys_write_without_editor_capability_refuses_disk_unchanged_message_set() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let d = test_dispatcher_with_mem().await;
        let s = |v: &str| v.to_string();
        d.kernel()
            .vfs()
            .write_all(Path::new("/mem/note.txt"), b"hello")
            .await
            .unwrap();

        let (_ctx, caller) = uncapable_caller(&d).await;
        let opened = d
            .dispatch(&[s("vi"), s("open"), s("/mem/note.txt")], &caller)
            .await;
        let id = session_of(&opened);

        let result = d
            .dispatch(
                &[s("vi"), s("keys"), id.to_string(), s("iX<Esc>:w<CR>")],
                &caller,
            )
            .await;
        // Missing `Capability::Editor` refuses BEFORE mutating the shared
        // `FileDocumentCache` buffer, so buffer and disk both stay unchanged.
        assert!(
            matches!(&result, KjResult::Err(m) if m.contains("capability")),
            "expected capability refusal before buffer mutation, got {result:?}"
        );
        let state = d
            .kernel()
            .editor_state_for(crate::editor::EditorSessionId::from_u64(id), caller.inv.actor_id)
            .unwrap();
        assert_eq!(state.dirty, false, "the buffer must stay clean");
        assert_eq!(state.text, "hello", "shared buffer mutations require Capability::Editor");

        assert_eq!(
            d.kernel()
                .vfs()
                .read_all(Path::new("/mem/note.txt"))
                .await
                .unwrap(),
            b"hello",
            "disk must be unchanged when the write is refused"
        );

        // With the capability granted, the same batch flushes for real — a
        // second, untouched file so this half can't inherit the first
        // session's still-open, never-flushed cache entry.
        d.kernel()
            .vfs()
            .write_all(Path::new("/mem/note2.txt"), b"hello")
            .await
            .unwrap();
        let (ctx2, caller2) = uncapable_caller(&d).await;
        grant_editor(&d, ctx2);
        let opened2 = d
            .dispatch(&[s("vi"), s("open"), s("/mem/note2.txt")], &caller2)
            .await;
        let id2 = session_of(&opened2);
        let written = d
            .dispatch(
                &[s("vi"), s("keys"), id2.to_string(), s("iY<Esc>:w<CR>")],
                &caller2,
            )
            .await;
        match written {
            KjResult::Ok { data: Some(dd), .. } => {
                assert_eq!(dd["dirty"], false, "the checkpoint advances once the write lands");
            }
            other => panic!("expected ok-with-data, got {other:?}"),
        }
        assert_eq!(
            d.kernel()
                .vfs()
                .read_all(Path::new("/mem/note2.txt"))
                .await
                .unwrap(),
            b"Yhello",
            "with the capability, `:w` must actually flush to disk"
        );
    }

    #[tokio::test]
    async fn insert_without_editor_capability_refuses_before_buffer_mutation() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let d = test_dispatcher_with_mem().await;
        let s = |v: &str| v.to_string();
        d.kernel()
            .vfs()
            .write_all(Path::new("/mem/paste.txt"), b"hello")
            .await
            .unwrap();
        let (_ctx, caller) = uncapable_caller(&d).await;
        let opened = d.dispatch(&[s("vi"), s("open"), s("/mem/paste.txt")], &caller).await;
        let id = session_of(&opened);

        let res = d.dispatch(&[s("vi"), s("insert"), id.to_string(), s("PASTED")], &caller).await;
        assert!(matches!(res, KjResult::Err(_)), "insert without editor cap must refuse: {res:?}");
        let state = d.kernel().editor_state_for(crate::editor::EditorSessionId::from_u64(id), caller.inv.actor_id).unwrap();
        assert_eq!(state.text, "hello", "buffer must stay untouched");
        assert!(!state.dirty);
    }

    #[tokio::test]
    async fn in_batch_move_to_config_refuses_buffer_mutation() {
        use crate::vfs::{ConfigWrites, LocalBackend, VfsOps as _};
        use std::path::Path;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cfg")).unwrap();
        std::fs::write(dir.path().join("cfg/gate.toml"), "orig\n").unwrap();
        let d = test_dispatcher_with_mem().await;
        d.kernel().mount("/config/kernel", LocalBackend::new(dir.path().join("cfg")).config_safe()).await;
        d.kernel().vfs().write_all(Path::new("/mem/first.txt"), b"one\n").await.unwrap();
        let (ctx, caller) = uncapable_caller(&d).await;
        grant_editor(&d, ctx);

        let (id, _) = d
            .kernel()
            .editor_open_list(
                &["/mem/first.txt".to_string(), "/config/kernel/gate.toml".to_string()],
                Some(crate::editor::EditorOpener {
                    principal: caller.inv.principal_id,
                    performer: caller.inv.actor_id,
                    context_id: ctx,
                    reviewer: None,
                    session_id: caller.inv.session_id,
                }),
            )
            .await
            .unwrap();
        d.kernel()
            .editor_set_config_writes(
                id,
                std::sync::Arc::new(|| ConfigWrites::Character { name: "agent".into(), paths: vec![] }),
            )
            .unwrap();
        let reply = d
            .kernel()
            .editor_keys_guarded(id, ":n<CR>iINJECTED<Esc>", caller.inv.actor_id, true, None)
            .await;
        assert!(
            matches!(&reply, Err(msg) if msg.contains("read-only")),
            "moving to /config mid-batch must refuse mutation: {reply:?}"
        );
        let state = d.kernel().editor_state_for(id, caller.inv.actor_id).unwrap();
        assert_eq!(state.text, "orig", "moving to /config mid-batch must leave buffer untouched: {state:?}");
        assert!(!state.dirty, "buffer must stay clean");
        assert_eq!(std::fs::read_to_string(dir.path().join("cfg/gate.toml")).unwrap(), "orig\n");
    }
}
