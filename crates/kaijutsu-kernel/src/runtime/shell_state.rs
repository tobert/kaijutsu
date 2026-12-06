//! Durable cwd and exported environment for contextual command execution.

use std::sync::Arc;
use crate::kernel_db::{ContextShellRow, KernelDb};
use crate::runtime::embedded_kaish::EmbeddedKaish;
use kaijutsu_types::ContextId;

/// The durable surface of a context shell: working directory + exported env.
/// Snapshotted before and after a command so we can persist exactly what the
/// command changed. Local shell variables are not persisted.
pub struct ShellStateSnapshot {
    cwd: std::path::PathBuf,
    env: std::collections::BTreeMap<String, String>,
}

impl ShellStateSnapshot {
    /// This snapshot's cwd, when it differs from `before`'s.
    pub fn changed_cwd(&self, before: &ShellStateSnapshot) -> Option<String> {
        (self.cwd != before.cwd).then(|| self.cwd.to_string_lossy().into_owned())
    }

    /// This snapshot's cwd.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }
}

pub async fn snapshot_shell_state(kaish: &EmbeddedKaish) -> ShellStateSnapshot {
    ShellStateSnapshot {
        cwd: kaish.cwd().await,
        env: kaish.exported_vars().await.into_iter().collect(),
    }
}

/// Commit changed cwd and exports together. Unchanged values are left alone,
/// preserving concurrent edits that this command did not touch. Failure rolls
/// back the entire change and must be reported before command completion.
/// Skip write-back when execution switched contexts; those snapshots refer
/// to different contexts and cannot be compared.
pub fn persist_shell_state(
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    context_id: ContextId,
    before: &ShellStateSnapshot,
    after: &ShellStateSnapshot,
) -> Result<(), String> {
    validate_cwd(Some(&after.cwd))?;
    let db = kernel_db.lock();
    let transaction = db.conn_for_ledger().unchecked_transaction()
        .map_err(|e| format!("begin shell state write: {e}"))?;
    if after.cwd != before.cwd {
        db.upsert_context_shell(&ContextShellRow {
            context_id,
            cwd: Some(after.cwd.to_string_lossy().into_owned()),
            updated_at: kaijutsu_types::now_millis() as i64,
        }).map_err(|e| format!("persist context cwd: {e}"))?;
    }
    for (key, value) in &after.env {
        if before.env.get(key) != Some(value) {
            db.set_context_env(context_id, key, value)
                .map_err(|e| format!("persist context env {key}: {e}"))?;
        }
    }
    for key in before.env.keys() {
        if !after.env.contains_key(key) {
            db.delete_context_env(context_id, key)
                .map_err(|e| format!("delete context env {key}: {e}"))?;
        }
    }
    transaction.commit().map_err(|e| format!("commit shell state: {e}"))
}

/// Read the durable cwd. Only an absent value means unset; read failures and
/// relative paths refuse execution. Backend availability is checked by the shell.
pub fn context_cwd(kernel: &crate::Kernel, context_id: ContextId) -> Result<Option<std::path::PathBuf>, String> {
    read_context_cwd(&kernel.kernel_db().lock(), context_id)
}

pub(crate) fn read_context_cwd(db: &KernelDb, context_id: ContextId) -> Result<Option<std::path::PathBuf>, String> {
    let cwd = db.get_context_shell(context_id)
        .map_err(|error| format!("read context_shell for {context_id}: {error}"))?
        .and_then(|row| row.cwd)
        .map(std::path::PathBuf::from);
    validate_cwd(cwd.as_deref())?;
    Ok(cwd)
}

/// Move a context whose cwd `missing` no longer exists to `used`, or clear
/// its cwd when `used` is `None`, only while the stored cwd is still
/// `missing`. Returns the stored cwd when another writer changed it first;
/// that cwd stands and nothing is written.
pub(crate) fn move_missing_cwd(
    db: &KernelDb, context_id: ContextId, missing: &std::path::Path, used: Option<&std::path::Path>,
) -> Result<Option<std::path::PathBuf>, String> {
    let stored = read_context_cwd(db, context_id)?;
    if stored.as_deref() != Some(missing) {
        return Ok(Some(stored.unwrap_or_else(no_cwd_dir)));
    }
    db.upsert_context_shell(&ContextShellRow {
        context_id,
        cwd: used.map(|used| used.to_string_lossy().into_owned()),
        updated_at: kaijutsu_types::now_millis() as i64,
    }).map_err(|e| format!("persist context cwd {:?}: {e}", used))?;
    Ok(None)
}

/// The line a command adds to its output when it leaves `context` at cwd
/// `/`, or `None` for any other cwd.
///
/// `/` is accepted wherever a cwd is set, so a seat is never trapped; it is
/// almost always a mistake, so the command says so. See
/// `docs/shell-envelope.md`, "A cwd of `/`".
pub fn root_cwd_line(context: ContextId, cwd: &str) -> Option<String> {
    kaijutsu_types::shell_envelope::is_root_cwd(std::path::Path::new(cwd)).then(|| format!(
        "warning: context {short} has cwd /, which is almost always a mistake; \
         set its work tree with `kj context set '{short}' --cwd DIR`",
        short = context.short(),
    ))
}

/// Check that `path` is a directory the context shell's `cd` enters.
///
/// The check runs through a shell built for `identity`, so it sees what
/// `cd` sees: the kernel mount table and the shell's own `/v/docs` and
/// `/v/swap`. `kj context create|set --cwd`, `kj fork --pwd`, and the
/// `setContextCwd` RPC all use it. The error names the path.
pub async fn check_shell_cwd(
    dispatcher: &crate::kj::KjDispatcher,
    identity: super::context_shell::ShellIdentity,
    path: &std::path::Path,
) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("'{}' is not an absolute path", path.display()));
    }
    // Boxed: callers are themselves large `kj` futures.
    let kaish = Box::pin(EmbeddedKaish::for_context(
        dispatcher, "cwd-check", identity,
        super::context_shell::ShellPolicy::Internal,
        super::context_shell::ShellCwd::Captured(None),
        dispatcher.semantic_index(), dispatcher.block_source(),
    )).await.map_err(|error| format!("could not check '{}': {error:#}", path.display()))?;
    if kaish.try_set_cwd(path.to_path_buf()).await {
        Ok(())
    } else {
        Err(format!("'{}' is not a directory", path.display()))
    }
}

pub(crate) fn validate_cwd(cwd: Option<&std::path::Path>) -> Result<(), String> {
    if let Some(path) = cwd {
        if !path.is_absolute() {
            return Err(format!("cwd '{}' must be absolute; set a valid cwd before executing", path.display()));
        }
    }
    Ok(())
}

/// Where a context with no cwd runs: the kernel process's working
/// directory, the place its deployment declares (`WORKDIR /workspace` in
/// the image, `WorkingDirectory=` in a host service), or the home directory
/// when that is `/` or cannot be read.
pub fn no_cwd_dir() -> std::path::PathBuf {
    no_cwd_dir_from(std::env::current_dir().ok().as_deref(), &kaish_kernel::home_dir())
}

fn no_cwd_dir_from(process: Option<&std::path::Path>, home: &std::path::Path) -> std::path::PathBuf {
    match process {
        Some(dir) if dir.is_absolute() && dir.parent().is_some() => dir.to_path_buf(),
        _ => home.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {

    /// A context with no cwd runs where the kernel runs, unless that is `/`
    /// or unknown; then it runs in the home directory.
    ///
    /// Falsified by always answering the home directory.
    #[test]
    fn a_context_with_no_cwd_runs_where_the_kernel_runs() {
        let home = std::path::Path::new("/var/lib/kaijutsu");
        assert_eq!(no_cwd_dir_from(Some(std::path::Path::new("/workspace")), home), std::path::Path::new("/workspace"));
        assert_eq!(no_cwd_dir_from(Some(std::path::Path::new("/")), home), home, "`/` is almost always a mistake");
        assert_eq!(no_cwd_dir_from(None, home), home);
    }
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher};
    use kaijutsu_types::PrincipalId;

    #[tokio::test]
    async fn moving_a_missing_cwd_leaves_a_newer_one_alone() {
        let dispatcher = test_dispatcher().await;
        let context = register_context(&dispatcher, Some("moved"), None, PrincipalId::new());
        let db = dispatcher.kernel_db().lock();
        let set = |cwd: &str| db.upsert_context_shell(&ContextShellRow {
            context_id: context, cwd: Some(cwd.into()), updated_at: 0,
        }).unwrap();
        let (missing, used) = (std::path::Path::new("/gone/deep"), std::path::Path::new("/gone"));

        set("/gone/deep");
        assert_eq!(move_missing_cwd(&db, context, missing, Some(used)).unwrap(), None);
        assert_eq!(read_context_cwd(&db, context).unwrap().as_deref(), Some(used));

        // Another writer moved the context after the probe read it.
        set("/newer");
        assert_eq!(move_missing_cwd(&db, context, missing, Some(used)).unwrap().as_deref(),
            Some(std::path::Path::new("/newer")));
        assert_eq!(read_context_cwd(&db, context).unwrap().as_deref(), Some(std::path::Path::new("/newer")));
    }

    #[tokio::test]
    async fn shell_state_rejects_relative_cwd_before_persisting_exports() {
        let dispatcher = test_dispatcher().await;
        let context = register_context(&dispatcher, Some("relative"), None, PrincipalId::new());
        let before = ShellStateSnapshot { cwd: "/before".into(), env: Default::default() };
        let after = ShellStateSnapshot { cwd: "relative/path".into(),
            env: [("KEEP".into(), "unchanged".into())].into_iter().collect() };
        let error = persist_shell_state(dispatcher.kernel_db(), context, &before, &after)
            .expect_err("relative cwd must not poison the next execution");
        assert!(error.contains("must be absolute"), "{error}");
        let db = dispatcher.kernel_db().lock();
        assert!(db.get_context_shell(context).unwrap().is_none());
        assert!(db.get_context_env(context).unwrap().is_empty());
    }

    #[tokio::test]
    async fn shell_state_write_failure_does_not_commit_partial_changes() {
        let dispatcher = test_dispatcher().await;
        let context = register_context(&dispatcher, Some("state"), None, PrincipalId::new());
        let before = ShellStateSnapshot { cwd: "/before".into(), env: Default::default() };
        let after = ShellStateSnapshot { cwd: "/after".into(),
            env: [("A".into(), "first".into()), ("Z".into(), "fail".into())].into_iter().collect() };
        {
            let db = dispatcher.kernel_db().lock();
            db.upsert_context_shell(&ContextShellRow { context_id: context, cwd: Some("/before".into()), updated_at: 0 }).unwrap();
            db.conn_for_ledger().execute_batch(
                "CREATE TRIGGER fail_last_export BEFORE INSERT ON context_env WHEN NEW.key = 'Z'
                 BEGIN SELECT RAISE(ABORT, 'export write failed'); END;"
            ).unwrap();
        }
        let result = persist_shell_state(dispatcher.kernel_db(), context, &before, &after);
        assert!(result.unwrap_err().contains("export write failed"));
        let db = dispatcher.kernel_db().lock();
        assert_eq!(db.get_context_shell(context).unwrap().unwrap().cwd.as_deref(), Some("/before"));
        assert!(db.get_context_env(context).unwrap().is_empty());
    }
}
