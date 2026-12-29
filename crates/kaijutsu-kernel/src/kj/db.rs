//! `kj db` — kernel database maintenance: hot backup and WAL checkpoint.
//!
//! ```text
//! kj db backup <path>       VACUUM INTO a fresh, compacted backup file
//! kj db checkpoint          PRAGMA wal_checkpoint(TRUNCATE) — flush WAL into kernel.db
//! ```
//!
//! Restore is deliberately **not** a verb here (see `DbCommand::Backup`'s
//! long help and `docs/operating.md`): the kernel
//! holds in-memory state a live file swap would desynchronize, so restoring
//! means stop kernel → replace kernel.db (+ drop -wal/-shm) → start kernel.

use clap::{Parser, Subcommand};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "db",
    about = "Kernel database maintenance: hot backup and WAL checkpoint",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct DbArgs {
    #[command(subcommand)]
    command: DbCommand,
}

#[derive(Subcommand, Debug)]
enum DbCommand {
    /// Backup kernel.db to path via SQLite VACUUM INTO.
    #[command(
        long_about = "Backup kernel.db to path via SQLite VACUUM INTO. \
                      Only a person runs it. The path must be absolute and \
                      must not already exist. \
                      Restore is deliberately NOT a kj verb: stop the kernel, \
                      replace kernel.db (removing any -wal and -shm siblings), \
                      and start the kernel."
    )]
    Backup {
        /// Absolute destination path for the backup file.
        path: String,
    },
    /// Flush the WAL into kernel.db.
    #[command(
        long_about = "Flush the WAL into kernel.db by running a checkpoint."
    )]
    Checkpoint,
}

impl KjDispatcher {
    pub(crate) async fn dispatch_db(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<DbArgs>("db", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        // Both leaves touch the on-disk database directly — operator
        // authority, same rationale as `kj cas put`/`kj doc create`.
        if let Err(denied) = self.require_cap(caller, crate::mcp::Capability::Operator, "db") {
            return denied;
        }

        // A backup is a full copy of every context, character and grant
        // the kernel keeps, written where the caller names: a person's act,
        // as reading the databases directly is (`docs/operating.md`).
        if matches!(parsed.command, DbCommand::Backup { .. }) {
            if !caller.is_direct_request()
                || self.kernel().session_holds_other_key(caller.inv.session_id)
            {
                return KjResult::Err(
                    "kj db backup: only a person directly (not a delegated, turn, or rc invocation) \
                     backs up the kernel's database. Nothing was written"
                        .to_string(),
                );
            }
            match self.kernel_db().lock().is_live_person(caller.inv.actor_id) {
                Ok(true) => {}
                Ok(false) => {
                    return KjResult::Err(
                        "kj db backup: only a person backs up the kernel's database, from their own seat; \
                         a character holding operator does not, because the copy carries every context and \
                         grant the kernel keeps. Nothing was written"
                            .to_string(),
                    );
                }
                Err(e) => return KjResult::Err(format!("kj db backup: {e}")),
            }
        }
        // Not into the kernel's own state, even for a person: no raw-path verb
        // writes there (`vfs::config_writes::refuse_host_write`).
        if let DbCommand::Backup { path } = &parsed.command
            && let Err(e) = self.refuse_host_write(caller, path).await
        {
            return KjResult::Err(format!("kj db backup: {e}"));
        }
        match parsed.command {
            DbCommand::Backup { path } => self.db_backup(&path),
            DbCommand::Checkpoint => self.db_checkpoint(),
        }
    }

    fn db_backup(&self, path_str: &str) -> KjResult {
        let path = std::path::Path::new(path_str);
        if !path.is_absolute() {
            return KjResult::Err(format!(
                "kj db backup: '{path_str}' is not absolute — the kernel process's working \
                 directory is not your shell's, so a relative path can't be resolved \
                 predictably. Pass an absolute path, e.g. /home/you/backups/kernel-2026-08-03.db"
            ));
        }

        {
            let db = self.kernel_db().lock();
            if let Err(e) = db.vacuum_into(path) {
                return KjResult::Err(format!("kj db backup: {path_str}: {e}"));
            }
        }

        let size = match std::fs::metadata(path) {
            Ok(m) => m.len(),
            // VACUUM INTO reported success; a missing/unreadable file after
            // that would be a filesystem-level surprise worth surfacing
            // rather than silently omitting the size.
            Err(e) => {
                return KjResult::Err(format!(
                    "kj db backup: wrote {path_str} but could not stat it afterward: {e}"
                ));
            }
        };

        let record = serde_json::json!({
            "path": path_str,
            "bytes": size,
        });
        KjResult::ok_with_data(format!("backed up kernel.db to {path_str} ({size} bytes)\n"), record)
    }

    fn db_checkpoint(&self) -> KjResult {
        let (busy, log_frames, checkpointed_frames) = {
            let db = self.kernel_db().lock();
            match db.checkpoint() {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj db checkpoint: {e}")),
            }
        };
        let is_busy = busy != 0;
        let record = serde_json::json!({
            "busy": is_busy,
            "log_frames": log_frames,
            "checkpointed_frames": checkpointed_frames,
        });
        let msg = if is_busy {
            format!(
                "checkpoint incomplete (busy) — {checkpointed_frames}/{log_frames} WAL frames \
                 checkpointed; a concurrent reader/writer blocked a full TRUNCATE. kernel.db-wal \
                 still holds uncommitted-to-main history; retry once other activity quiets.\n"
            )
        } else {
            format!(
                "checkpoint complete — {checkpointed_frames}/{log_frames} WAL frames flushed, \
                 kernel.db-wal truncated to zero\n"
            )
        };
        KjResult::ok_with_data(msg, record)
    }
}

// Verb class: kj/effect.rs
impl Classify for DbArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for DbCommand {
    fn effect(&self) -> Effect {
        match self {
            DbCommand::Backup { .. } | DbCommand::Checkpoint => Effect::Write,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use crate::kj::KjResult;

    /// The person `ann`, a live root making a direct request with her verified
    /// user key from her root console holding House + Operator.
    fn person(d: &super::KjDispatcher) -> crate::kj::KjCaller {
        let ann = test_reviewer_principal();
        let console = register_root_context(d);
        {
            let mut db = d.kernel_db().lock();
            db.assign_stand_in_character(console, ann).unwrap();
            db.set_character_root_ctx(ann, Some(console)).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::House);
            binding.grant(crate::mcp::Capability::Operator);
            db.upsert_context_binding(console, &binding).unwrap();
        }
        let session = kaijutsu_types::SessionId::new();
        d.kernel().register_session_user_key(session, std::sync::Arc::new(|| true));
        crate::kj::KjCaller::new(
            crate::invocation::Invocation::new(ann, Some(console), session).with_actor(ann, Some(ann)),
        )
    }

    /// A backup is a person's act: a character past every capability gate,
    /// operator included, is refused and told why, and nothing is written.
    ///
    /// Falsified by dropping the `PersonDirect` / `is_live_person` check, or
    /// (for the data-dir case) its `refuse_host_write`.
    #[tokio::test]
    async fn db_backup_is_a_persons_act() {
        let d = test_dispatcher().await;
        let actor = d.kernel_db().lock().get_character_by_name(TEST_PERFORMER).unwrap().unwrap().principal_id;
        let character = test_caller().with_actor(actor, Some(test_reviewer_principal()));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("refused.db");
        let refused = d.dispatch(&[s("db"), s("backup"), out.to_str().unwrap().to_string()], &character).await;
        assert!(!refused.is_ok(), "a character's backup: {refused:?}");
        assert!(
            refused.message().contains("live person") || refused.message().contains("only a person backs up"),
            "{}",
            refused.message()
        );
        assert!(!out.exists(), "nothing written");
        let owner = person(&d);
        let done = d.dispatch(&[s("db"), s("backup"), out.to_str().unwrap().to_string()], &owner).await;
        assert!(done.is_ok(), "the person's backup: {}", done.message());
        assert!(out.exists());
        // Not into the kernel's own state, even for the person.
        let data_dir = d.kernel().vfs().kernel_state().first().expect("the kernel records its data dir").clone();
        for inside in [data_dir.join("backup.db"), data_dir.join("cas").join("backup.db")] {
            let refused = d.dispatch(&[s("db"), s("backup"), inside.to_str().unwrap().to_string()], &owner).await;
            assert!(!refused.is_ok() && refused.message().contains("kernel's own state"), "{inside:?}: {refused:?}");
            assert!(!inside.exists(), "{inside:?}");
        }
    }

    // ── kj db / kj db backup help ─────────────────────────────────────

    // ── kj db backup ───────────────────────────────────────────────────

    #[tokio::test]
    async fn db_backup_relative_path_errors() {
        let d = test_dispatcher().await;
        let c = person(&d);

        let result = d
            .dispatch(&[s("db"), s("backup"), s("relative/path.db")], &c)
            .await;
        assert!(!result.is_ok(), "relative path must be rejected");
        assert!(
            result.message().contains("not absolute"),
            "got: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn db_backup_absolute_path_succeeds_and_reports_size() {
        let d = test_dispatcher().await;
        let c = person(&d);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("kernel-backup.db");

        let result = d
            .dispatch(
                &[s("db"), s("backup"), out.to_str().unwrap().to_string()],
                &c,
            )
            .await;
        assert!(result.is_ok(), "backup failed: {}", result.message());
        assert!(out.exists(), "backup file must exist on disk");
        let meta = std::fs::metadata(&out).unwrap();
        assert!(meta.len() > 0, "backup file must be non-empty");

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["path"], out.to_str().unwrap());
                assert_eq!(v["bytes"], meta.len());
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn db_backup_target_exists_errors_cleanly() {
        let d = test_dispatcher().await;
        let c = person(&d);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("already-here.db");
        std::fs::write(&out, b"occupying the name").unwrap();

        let result = d
            .dispatch(
                &[s("db"), s("backup"), out.to_str().unwrap().to_string()],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "must not overwrite an existing file");
        // Untouched: proves no pre-delete-then-recreate happened.
        assert_eq!(std::fs::read(&out).unwrap(), b"occupying the name");
    }

    #[tokio::test]
    async fn db_backup_denied_without_operator_capability() {
        let d = test_dispatcher().await;
        // A fresh, never-registered context: `get_context_binding` returns
        // no row for it, so `require_cap` denies by default. (`require_cap`
        // reads the KernelDb row directly, so a *registered* context's
        // DB-persisted grant would still apply.)
        let c = caller_with_context(kaijutsu_types::ContextId::new());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("denied.db");

        let result = d
            .dispatch(
                &[s("db"), s("backup"), out.to_str().unwrap().to_string()],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "backup without Operator cap must be denied");
        assert!(!out.exists(), "denied backup must not write a file");
    }

    // ── kj db checkpoint ───────────────────────────────────────────────

    #[tokio::test]
    async fn db_checkpoint_reports_non_busy() {
        let d = test_dispatcher().await;
        let c = test_caller();

        // The test dispatcher's KernelDb is in-memory (no WAL file), but
        // `PRAGMA wal_checkpoint` on an in-memory/non-WAL db still succeeds
        // and reports non-busy — proves the dispatch plumbing (lock, call,
        // shape the result) end to end.
        let result = d.dispatch(&[s("db"), s("checkpoint")], &c).await;
        assert!(result.is_ok(), "checkpoint failed: {}", result.message());
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["busy"], false);
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn db_checkpoint_denied_without_operator_capability() {
        let d = test_dispatcher().await;
        // See comment in db_backup_denied_without_operator_capability for
        // why an unregistered context (not a cleared-binding registered one)
        // is the right fixture for this gate.
        let c = caller_with_context(kaijutsu_types::ContextId::new());

        let result = d.dispatch(&[s("db"), s("checkpoint")], &c).await;
        assert!(!result.is_ok(), "checkpoint without Operator cap must be denied");
    }
}
