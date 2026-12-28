//! `vi` opens kernel-owned editor sessions through the same entry
//! point as `kj vi open`. The opener retains the invocation identity and
//! context at open; editor signals target the requester. See `docs/vi.md`.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use kaish_kernel::interpreter::ExecResult;
use kaish_kernel::tools::{ParamSchema, ToolArgs, ToolCtx, ToolSchema};
use kaish_kernel::{ast::Value, Tool};

use kaijutsu_types::PrincipalId;

use crate::editor::EditorOpener;
use crate::kj::KjDispatcher;
use crate::vfs::VfsOps;
use super::context_shell::ShellIdentity;
use super::context_engine::{SessionContextExt, SessionContextMap};

/// kaish builtin that opens an editor session via `Kernel::editor_open`.
///
/// Registered under the name `vi`; `name` is the registry key this instance
/// answers to.
///
/// Requester, performer, reviewer, and session remain fixed for the invocation.
/// Resolve its current context when opening, then retain that complete opener
/// on the editor session; its requester and performer may type into it.
pub struct ViBuiltin {
    dispatcher: Arc<KjDispatcher>,
    name: &'static str,
    identity: ShellIdentity,
    session_contexts: SessionContextMap,
}

impl ViBuiltin {
    pub fn new(dispatcher: Arc<KjDispatcher>, name: &'static str,
        identity: ShellIdentity, session_contexts: SessionContextMap) -> Self {
        Self { dispatcher, name, identity, session_contexts }
    }
}

#[async_trait]
impl Tool for ViBuiltin {
    fn name(&self) -> &str {
        self.name
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            self.name,
            "Open a vi editor session over one or more files (kernel-owned; \
             drive it with `kj vi keys/state/save/quit`). A relative path is \
             read from the current directory. Several paths make an \
             argument list: `:n` and `:N` move through it. A path already open in \
             one of your sessions joins that session. `vi -r` lists the argument \
             lists a restart cut off, newest first: number, recovery id, age, the \
             character that opened it, and the files with the current one in \
             brackets and a `+` after each file with unsaved changes. `vi -r <n>` \
             reopens list n (digits: a number from that listing; otherwise a recovery id prefix) \
             for you, at the same file with each cursor restored; a file with \
             unsaved changes opens modified against the file on disk, so `:w` \
             writes it and `ZQ` restores the disk text.",
        )
        .param(
            ParamSchema::optional(
                "path",
                "string",
                Value::Null,
                "Files to edit; quote a path with spaces. With -r: the list to reopen",
            )
            .positional(),
        )
        .param(
            ParamSchema::new("recover", "bool")
                .with_aliases(["r"])
                .with_description("List recoverable argument lists, or reopen the one named"),
        )
        .example(
            "Edit one file",
            "vi /work/project/notes.md",
        )
        .example("Edit every Rust file here, one after another", "vi *.rs")
        .example("List the lists a restart cut off", "vi -r")
        .example("Reopen the second one", "vi -r 2")
    }

    async fn execute(&self, args: ToolArgs, ctx: &mut dyn ToolCtx) -> ExecResult {
        // kaish expands globs before the builtin runs, so `vi *.rs` arrives
        // as one word per file. A path with a space must be quoted to stay
        // one word.
        let paths: Vec<String> = args
            .positional
            .iter()
            .enumerate()
            .map(|(i, v)| match v {
                Value::String(s) => s.clone(),
                // `vi -r 2`: the pick is a number, which arrives typed.
                Value::Int(_) => args.positional_text(i).unwrap_or_default(),
                other => format!("{other:?}"),
            })
            .collect();
        let recover = args.has_flag("recover") || args.has_flag("r");
        if recover && paths.is_empty() {
            return match self.dispatcher.kernel().editor_recoveries(&[self.identity.requester, self.identity.performer]) {
                Ok(lists) => {
                    let mut result =
                        ExecResult::success(crate::kernel::render_recoverable_lists(&lists));
                    let data = serde_json::to_value(&lists).expect("RecoverableList serializes");
                    result.data = Some(kaish_kernel::interpreter::json_to_value(data));
                    result
                }
                Err(e) => ExecResult::failure(1, format!("{}: {e}", self.name)),
            };
        }
        if recover && paths.len() > 1 {
            return ExecResult::failure(
                2,
                format!("{0}: -r takes one list\nusage: {0} -r [<n>]", self.name),
            );
        }
        if paths.is_empty() {
            return ExecResult::failure(
                2,
                format!("{}: missing path\nusage: {} <path>...", self.name, self.name),
            );
        }

        let Some(context_id) = self.session_contexts.current(&self.identity.session) else {
            return ExecResult::failure(1, format!("{}: no active context joined", self.name));
        };
        let opener = EditorOpener {
            principal: self.identity.requester, performer: self.identity.performer,
            reviewer: self.identity.reviewer, context_id, session_id: self.identity.session,
        };
        // The VFS roots a bare name at `/`, so name each file from the caller's
        // cwd, and fold `..` here: sessions, documents and swaps are keyed by
        // this string. Not `ctx.resolve_path`, which folds from the spelling
        // alone and so opens the wrong file behind a link.
        let paths: Vec<String> = if recover {
            // A list selector, not a path.
            paths
        } else {
            let mut resolved = Vec::with_capacity(paths.len());
            for path in &paths {
                let full = fold_dotdot(self.dispatcher.kernel().vfs().as_ref(), &ctx.cwd().join(path)).await;
                match full.into_os_string().into_string() {
                    Ok(full) => resolved.push(full),
                    Err(full) => return ExecResult::failure(1, format!("{}: path is not UTF-8: {full:?}", self.name)),
                }
            }
            resolved
        };
        let kernel = self.dispatcher.kernel();
        let (opened, verb) = if recover {
            (kernel.editor_recover_signaled(&paths[0], opener).await, "recovered")
        } else {
            (kernel.editor_open_signaled(&paths, Some(opener)).await, "opened")
        };
        match opened {
            Ok((id, st)) => {
                let session = id.as_u64();
                let note = st.message.as_deref().map(|m| format!("\n{m}")).unwrap_or_default();
                let mut result = ExecResult::success(format!(
                    "{verb} editor session {session} on {}{} \
                     — drive it with `kj vi keys '{session}' …`{note}",
                    st.path,
                    kaijutsu_types::editor::arg_position_label(st.arg_index, st.arg_count)
                        .map(|p| format!(" {p}"))
                        .unwrap_or_default(),
                ));
                // The one shared editor-state shape (`EditorState::to_json`), so
                // a driver reads the session id + buffer the same way it would
                // from `kj vi open`.
                result.data = Some(kaish_kernel::interpreter::json_to_value(st.to_json(id)));
                result
            }
            Err(e) => ExecResult::failure(1, format!("{}: {e}", self.name)),
        }
    }
}

/// `path` with `.`, repeated separators and every exact `name/..` dropped.
/// `..` cancels `name` only when the VFS reports `name` as a directory and not a
/// link; otherwise (a link, a file, a failed lookup) it stays for the backend
/// to resolve or refuse. `..` at `/` is `/`.
async fn fold_dotdot(vfs: &impl VfsOps, path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::ParentDir if out == Path::new("/") => {}
            Component::ParentDir => {
                // `getattr` does not follow a final link. A kept `..` cannot
                // be cancelled by the next one.
                let exact = matches!(out.components().next_back(), Some(Component::Normal(_)))
                    && vfs.getattr(&out).await.is_ok_and(|attr| attr.is_dir());
                if exact {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// kaish builtin `fg` — re-foreground the editor suspended with Ctrl+Z (the Unix
/// job-control metaphor: work in vi, Ctrl+Z to the shell, `fg` to come back).
/// Re-fires the `open_editor` signal for the caller's most-recent session, so the
/// app pops back to the editor via the same path a fresh `vi` uses.
pub struct FgBuiltin {
    dispatcher: Arc<KjDispatcher>,
    /// The principal running `fg` (captured at construction, like [`ViBuiltin`]'s
    /// opener — the kaish `ToolCtx` carries no kaijutsu principal). `resume_editor`
    /// foregrounds this principal's most-recent session and no one else's.
    /// `None` for a headless build, which then finds no session.
    caller: Option<PrincipalId>,
}

impl FgBuiltin {
    pub fn new(dispatcher: Arc<KjDispatcher>, caller: Option<PrincipalId>) -> Self {
        Self { dispatcher, caller }
    }
}

#[async_trait]
impl Tool for FgBuiltin {
    fn name(&self) -> &str {
        "fg"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "fg",
            "Resume the editor you suspended with Ctrl+Z (job-control foreground).",
        )
        .example("Return to vi after peeking at the shell", "fg")
    }

    async fn execute(&self, _args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        // The caller (captured at construction) is whose suspended editor we
        // re-foreground; the signal fans to their app windows.
        match self.dispatcher.kernel().resume_editor(self.caller).await {
            Ok((id, st)) => {
                let session = id.as_u64();
                let mut result = ExecResult::success(format!("resuming editor session {session}"));
                result.data = Some(kaish_kernel::interpreter::json_to_value(st.to_json(id)));
                result
            }
            Err(e) => ExecResult::failure(1, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{test_caller, test_dispatcher_rc};
    use crate::runtime::context_engine::{session_context_map, SessionContextMap};
    use crate::runtime::embedded_kaish::EmbeddedKaish;
    use kaijutsu_types::{ContextId, PrincipalId, SessionId};
    use kaish_kernel::ExecuteOptions;

    /// Unique rc path (parse_rc_path needs SXX-name form), off the seeded tree.
    const P: &str = "/config/rc/vitest/create/S00-foo.kai";

    /// Build an `EmbeddedKaish` wired with the `vi` builtin against the
    /// rc dispatcher (so `/config/rc` is the real seeded host-directory mount).
    async fn embedded_with_vi(dispatcher: Arc<KjDispatcher>, ctx: ContextId) -> EmbeddedKaish {
        let blocks = dispatcher.block_store().clone();
        let kernel = dispatcher.kernel().clone();
        let session_id = SessionId::new();
        let session_contexts = session_context_map();
        session_contexts.insert(session_id, ctx);

        let configure_tools =
            move |_scm: SessionContextMap,
                  sid: SessionId,
                  tools: &mut kaish_kernel::ToolRegistry| {
                let identity = ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                    reviewer: None, context: ctx, session: sid };
                tools.register(ViBuiltin::new(dispatcher.clone(), "vi", identity, _scm));
            };

        EmbeddedKaish::build(
            crate::runtime::embedded_kaish::ShellSpec {
                session_contexts,
                ..crate::runtime::embedded_kaish::ShellSpec::new("test-vi", blocks, kernel, crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: ctx, session: session_id })
            },
            configure_tools,
        )
        .expect("EmbeddedKaish init")
    }

    /// `vi <rc path>` opens a real session on the owning block: the message names
    /// a session id and the structured `.data` carries the block's current text.
    /// This is the front-door equivalent of the `kj vi open` e2e.
    #[tokio::test]
    async fn vi_opens_a_session_on_the_owning_rc_block() {
        let d = Arc::new(test_dispatcher_rc().await);
        let c = test_caller();
        let s = |v: &str| v.to_string();

        // Seed an rc script through the same VFS-direct path `kj rc` uses.
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c)
            .await;

        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;
        let res = kaish
            .execute_with_options(&format!("vi {P}"), ExecuteOptions::default())
            .await
            .expect("kaish exec");

        assert!(res.ok(), "vi should succeed: {res:?}");
        let out = res.text_out();
        assert!(
            out.contains("opened editor session"),
            "vi should report a session handle: {out}"
        );
        let data = res.data.as_ref().expect("vi emits structured data");
        let json = kaish_kernel::interpreter::value_to_json(data);
        assert_eq!(json["text"], "hello", "session must bind the owning block");
        assert!(
            json["session"].as_u64().is_some(),
            "data carries a numeric session id: {json}"
        );
    }

    /// `vi a b` opens one session over both files: the first is current and
    /// the list holds two. An unquoted `vi my notes.md` is two files the same
    /// way, so the path that does not exist fails when it is visited.
    #[tokio::test]
    async fn vi_with_two_paths_opens_one_session_over_the_list() {
        let d = Arc::new(test_dispatcher_rc().await);
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let second = "/config/rc/vitest/create/S01-bar.kai";
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c).await;
        d.dispatch(&[s("rc"), s("add"), s(second), s("--content"), s("world")], &c).await;

        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;
        let res = kaish
            .execute_with_options(&format!("vi {P} {second}"), ExecuteOptions::default())
            .await
            .expect("kaish exec");

        assert!(res.ok(), "two paths open one session: {res:?}");
        assert!(res.text_out().contains("(1 of 2)"), "{}", res.text_out());
        let json = kaish_kernel::interpreter::value_to_json(res.data.as_ref().expect("data"));
        assert_eq!(json["text"], "hello");
        assert_eq!(json["path"], P);
        assert_eq!((json["arg_index"].as_u64(), json["arg_count"].as_u64()), (Some(0), Some(2)));
    }

    /// `vi -r` lists the lists a restart cut off, `vi -r <n>` reopens one
    /// for the caller, and a plain `vi` is not mistaken for either.
    #[tokio::test]
    async fn vi_dash_r_lists_and_reopens_a_recoverable_list() {
        use crate::kernel_db::{RecoveryFile, RecoveryId};
        let d = Arc::new(test_dispatcher_rc().await);
        let c = test_caller();
        let s = |v: &str| v.to_string();
        let second = "/config/rc/vitest/create/S01-bar.kai";
        d.dispatch(&[s("rc"), s("add"), s(P), s("--content"), s("hello")], &c).await;
        d.dispatch(&[s("rc"), s("add"), s(second), s("--content"), s("one\ntwo")], &c).await;
        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;

        let none = kaish.execute_with_options("vi -r", ExecuteOptions::default()).await.expect("kaish exec");
        assert!(none.ok(), "{none:?}");
        assert_eq!(none.text_out().trim(), "no recoverable vi lists");

        let id = RecoveryId::new();
        let file = |path: &str, line| RecoveryFile { path: path.to_string(), visited: true, cursor_line: line, cursor_col: 1 };
        d.kernel_db()
            .lock()
            .write_editor_recovery(id, PrincipalId::system(), ContextId::new(), 1, &[file(P, 0), file(second, 1)])
            .unwrap();

        let listed = kaish.execute_with_options("vi -r", ExecuteOptions::default()).await.expect("kaish exec");
        assert!(listed.ok(), "{listed:?}");
        assert!(listed.text_out().contains(&format!("1  {}  ", id.short())), "{}", listed.text_out());
        assert!(listed.text_out().contains(&format!("system  {P} [{second}]")), "{}", listed.text_out());
        let json = kaish_kernel::interpreter::value_to_json(listed.data.as_ref().expect("list data"));
        assert_eq!(json[0]["recovery_id"], id.to_hex());

        let two = kaish.execute_with_options("vi -r 1 2", ExecuteOptions::default()).await.expect("kaish exec");
        assert!(!two.ok() && two.err.contains("takes one list"), "{two:?}");

        let opened = kaish.execute_with_options("vi -r 1", ExecuteOptions::default()).await.expect("kaish exec");
        assert!(opened.ok(), "{opened:?}");
        assert!(opened.text_out().contains("recovered editor session") && opened.text_out().contains("(2 of 2)"), "{}", opened.text_out());
        let json = kaish_kernel::interpreter::value_to_json(opened.data.as_ref().expect("session data"));
        assert_eq!((json["path"].as_str(), json["cursor"].as_u64()), (Some(second), Some(5)));

        let bad = kaish.execute_with_options("vi -r 1", ExecuteOptions::default()).await.expect("kaish exec");
        assert!(!bad.ok() && bad.err.contains("no recoverable vi lists"), "{bad:?}");
    }

    /// A quoted path with a space is one word, so it names one file. It
    /// fails here only because the file is not there.
    #[tokio::test]
    async fn vi_with_a_quoted_path_with_a_space_is_one_word() {
        let d = Arc::new(test_dispatcher_rc().await);
        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;
        let res = kaish
            .execute_with_options("vi \"/config/rc/vitest/create/S99 nope.kai\"", ExecuteOptions::default())
            .await
            .expect("kaish exec");

        assert!(!res.ok());
        assert!(res.err.contains("S99 nope.kai"), "one quoted word is one path: {}", res.err);
    }

    /// A path that resolves to nothing fails loud (no empty editor) — the
    /// resolver's fail-loud contract surfaced through the front door.
    #[tokio::test]
    async fn vi_on_a_missing_config_path_fails_loud() {
        let d = Arc::new(test_dispatcher_rc().await);
        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;
        let missing = "/config/rc/vitest/create/S99-nope.kai";
        let res = kaish
            .execute_with_options(&format!("vi {missing}"), ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(
            !res.ok(),
            "vi on a missing path must not silently open empty"
        );
    }

    /// A kaish shell over a dispatcher whose `/work` is a host tempdir holding
    /// `files`, each file's content being its own name under `/work`.
    async fn work_shell(files: &[&str]) -> (tempfile::TempDir, EmbeddedKaish) {
        let work = tempfile::tempdir().unwrap();
        for file in files {
            let host = work.path().join(file);
            std::fs::create_dir_all(host.parent().unwrap()).unwrap();
            std::fs::write(host, file).unwrap();
        }
        let d = Arc::new(test_dispatcher_rc().await);
        d.kernel().mount("/work", crate::vfs::backends::LocalBackend::new(work.path())).await;
        (work, embedded_with_vi(d, ContextId::new()).await)
    }

    /// Run `script` and hand back the editor state `vi` reported.
    async fn opened(kaish: &EmbeddedKaish, script: &str) -> serde_json::Value {
        let res = kaish.execute_with_options(script, ExecuteOptions::default()).await.expect("kaish exec");
        assert!(res.ok(), "`{script}` should succeed: {res:?}");
        kaish_kernel::interpreter::value_to_json(res.data.as_ref().expect("session data"))
    }

    fn path_and_text(state: &serde_json::Value) -> (&str, &str) {
        (state["path"].as_str().unwrap(), state["text"].as_str().unwrap())
    }

    /// A relative name is the caller's cwd plus the name, not `/` plus the name.
    #[tokio::test]
    async fn vi_reads_a_relative_path_from_the_callers_cwd() {
        for (script, path, text) in [
            ("cd /work; vi notes.md", "/work/notes.md", "notes.md"),
            ("cd /work; vi ./notes.md", "/work/notes.md", "notes.md"),
            ("cd /work; vi sub/inner.md", "/work/sub/inner.md", "sub/inner.md"),
            ("cd /work/sub; vi ../notes.md", "/work/notes.md", "notes.md"),
        ] {
            let (_work, kaish) = work_shell(&["notes.md", "sub/inner.md"]).await;
            let state = opened(&kaish, script).await;
            assert_eq!(path_and_text(&state), (path, text), "{script}");
        }
    }

    /// `..` after a link goes to the parent of the link's target, as the host
    /// does. Folding it from the name would open the file beside the link.
    #[tokio::test]
    async fn vi_leaves_dotdot_after_a_link_to_the_backend() {
        let (work, kaish) = work_shell(&["x.md", "deep/x.md", "deep/inner/keep"]).await;
        std::os::unix::fs::symlink("deep/inner", work.path().join("link")).unwrap();
        let state = opened(&kaish, "cd /work; vi link/../x.md").await;
        assert_eq!(path_and_text(&state), ("/work/link/../x.md", "deep/x.md"));
    }

    #[tokio::test]
    async fn vi_resolves_every_file_of_a_glob_and_of_a_list() {
        for script in ["cd /work; vi *.rs", "cd /work; vi a.rs ./b.rs"] {
            let (_work, kaish) = work_shell(&["a.rs", "b.rs"]).await;
            let state = opened(&kaish, script).await;
            assert_eq!(path_and_text(&state), ("/work/a.rs", "a.rs"), "{script}");
            assert_eq!(state["arg_count"], 2, "{script}");
            // The second file is in the list under its resolved spelling.
            let joined = opened(&kaish, "vi /work/b.rs").await;
            assert_eq!(joined["session"], state["session"], "{script}");
            assert_eq!(path_and_text(&joined), ("/work/b.rs", "b.rs"), "{script}");
        }
    }

    #[tokio::test]
    async fn vi_passes_an_absolute_path_through() {
        let (_work, kaish) = work_shell(&["notes.md", "sub/inner.md"]).await;
        let state = opened(&kaish, "cd /work/sub; vi /work/notes.md").await;
        assert_eq!(path_and_text(&state), ("/work/notes.md", "notes.md"));
    }

    #[tokio::test]
    async fn vi_joins_one_session_for_two_spellings_of_a_file() {
        let (_work, kaish) = work_shell(&["notes.md"]).await;
        let first = opened(&kaish, "cd /work; vi notes.md").await;
        for script in ["cd /work; vi ./notes.md", "vi /work/notes.md", "cd /; vi work//notes.md"] {
            assert_eq!(opened(&kaish, script).await["session"], first["session"], "{script}");
        }
    }

    /// The argument of `vi -r` picks a list; the cwd must not turn it into a path.
    #[tokio::test]
    async fn vi_dash_r_selector_is_not_resolved_against_the_cwd() {
        use crate::kernel_db::{RecoveryFile, RecoveryId};
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("notes.md"), "notes").unwrap();
        let d = Arc::new(test_dispatcher_rc().await);
        d.kernel().mount("/work", crate::vfs::backends::LocalBackend::new(work.path())).await;
        let file = RecoveryFile { path: "/work/notes.md".to_string(), visited: true, cursor_line: 0, cursor_col: 1 };
        for _ in 0..2 {
            d.kernel_db()
                .lock()
                .write_editor_recovery(RecoveryId::new(), PrincipalId::system(), ContextId::new(), 0, std::slice::from_ref(&file))
                .unwrap();
        }
        let kaish = embedded_with_vi(d.clone(), ContextId::new()).await;
        let state = opened(&kaish, "cd /work; vi -r 2").await;
        assert_eq!(path_and_text(&state), ("/work/notes.md", "notes"));
    }

    #[tokio::test]
    async fn vi_dotdot_joins_the_session_on_the_plain_name() {
        let (_work, kaish) = work_shell(&["notes.md", "sub/inner.md"]).await;
        let first = opened(&kaish, "vi /work/notes.md").await;
        let second = opened(&kaish, "cd /work/sub; vi ../notes.md").await;
        assert_eq!(second["session"], first["session"]);
        assert_eq!(path_and_text(&second), ("/work/notes.md", "notes.md"));
    }

    #[tokio::test]
    async fn vi_lists_two_spellings_of_a_file_once() {
        let (_work, kaish) = work_shell(&["notes.md", "sub/inner.md"]).await;
        let state = opened(&kaish, "cd /work/sub; vi ../notes.md /work/notes.md").await;
        assert_eq!(state["arg_count"], 1, "{state}");
    }

    /// `sub` is a real directory under the link's target, so `sub/..` cancels;
    /// the link before it stays for the backend to follow.
    #[tokio::test]
    async fn vi_folds_a_plain_directory_behind_a_link() {
        let (work, kaish) = work_shell(&["x.md", "deep/inner/x.md", "deep/inner/sub/keep"]).await;
        std::os::unix::fs::symlink("deep/inner", work.path().join("link")).unwrap();
        let state = opened(&kaish, "cd /work; vi link/sub/../x.md").await;
        assert_eq!(path_and_text(&state), ("/work/link/x.md", "deep/inner/x.md"));
    }

    #[tokio::test]
    async fn vi_dotdot_leaves_a_mount_root_and_stops_at_slash() {
        let (work, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(work.path().join("notes.md"), "notes").unwrap();
        std::fs::write(other.path().join("o.md"), "other").unwrap();
        let d = Arc::new(test_dispatcher_rc().await);
        d.kernel().mount("/work", crate::vfs::backends::LocalBackend::new(work.path())).await;
        d.kernel().mount("/other", crate::vfs::backends::LocalBackend::new(other.path())).await;
        let kaish = embedded_with_vi(d, ContextId::new()).await;

        let state = opened(&kaish, "cd /work; vi ../other/o.md").await;
        assert_eq!(path_and_text(&state), ("/other/o.md", "other"));
        let state = opened(&kaish, "cd /work; vi ../../../../work/notes.md").await;
        assert_eq!(path_and_text(&state), ("/work/notes.md", "notes"));
    }

    /// A name that cannot be looked up is not folded away: the host refuses
    /// `gone/../notes.md` too.
    #[tokio::test]
    async fn vi_keeps_dotdot_after_a_missing_name() {
        let (_work, kaish) = work_shell(&["notes.md"]).await;
        let res = kaish
            .execute_with_options("cd /work; vi gone/../notes.md", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(!res.ok() && res.err.contains("/work/gone/../notes.md"), "{res:?}");
    }

    /// The guard judges the folded name as it judges the plain one.
    #[tokio::test]
    async fn vi_dotdot_does_not_step_around_the_authority_guard() {
        use crate::vfs::backends::{AuthorityGuard, LocalBackend};
        let work = tempfile::tempdir().unwrap();
        let rc = work.path().join("rc");
        std::fs::create_dir_all(rc.join("claude/create")).unwrap();
        std::fs::write(rc.join("claude/authority.toml"), "guarded\n").unwrap();
        let d = Arc::new(test_dispatcher_rc().await);
        d.kernel().mount("/work", AuthorityGuard::new(LocalBackend::new(work.path()), &rc)).await;
        let kaish = embedded_with_vi(d, ContextId::new()).await;
        let res = kaish
            .execute_with_options("cd /work/rc/claude/create; vi ../authority.toml", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(!res.ok() && res.err.contains("cannot open '/work/rc/claude/authority.toml'"), "{res:?}");
    }
}
