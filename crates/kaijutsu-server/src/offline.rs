//! Offline administration: the data-directory lock, and `kaijutsu-server kj`
//! — running one `kj` verb against a stopped kernel.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kaijutsu_kernel::{KjCaller, KjResult};
use kaijutsu_types::SessionId;

use crate::config_mounts::ConfigMounts;
use crate::rpc::SharedKernel;

/// The data directory [`crate::rpc::create_shared_kernel`] resolves (`data_dir` or XDG default).
pub fn resolve_data_dir(data_dir: Option<&Path>) -> PathBuf {
    data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::rpc::kernel_data_dir)
}

/// Consolidate only the selected pair, under the same lock as the server.
pub fn consolidate_console(data_dir: &Path, owner: &str, replace: &str) -> Result<kaijutsu_types::ContextId, String> {
    let previous = kaijutsu_types::ContextId::parse(replace).map_err(|e| format!("need the full model console id: {e}"))?;
    let path = data_dir.join("kernel.db");
    if !path.is_file() {
        return Err(format!("no database at {}", path.display()));
    }
    let _lock = KernelLock::acquire(data_dir)?;
    let db = kaijutsu_kernel::KernelDb::open(path).map_err(|e| e.to_string())?;
    db.consolidate_console(owner, previous).map_err(|e| e.to_string())
}

/// Exclusive advisory `flock` on `<data_dir>/kernel.lock`, held until drop so
/// the server and `kj` cannot open `kernel.db` concurrently. Drop unlocks
/// explicitly: a child between fork and exec shares the descriptor, so closing
/// ours alone would leave the lock held until the child execs.
pub struct KernelLock {
    _file: File,
    path: PathBuf,
}

impl KernelLock {
    /// Acquire the lock non-blockingly, failing immediately if already held.
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("{}: {e}", data_dir.display()))?;
        let path = data_dir.join("kernel.lock");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        // SAFETY: `file` owns a valid, open file descriptor for the duration
        // of this call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            // EWOULDBLOCK (== EAGAIN on Linux) is `flock`'s documented signal
            // for "already held, and LOCK_NB refused to wait" — every other
            // errno is a real failure (permissions, no space, a dead mount)
            // that contention's fixed text would misreport.
            return Err(if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
                format!(
                    "{} is held by another kaijutsu-server or kj — stop the service, or wait \
                     for the other kj, then try again",
                    path.display()
                )
            } else {
                format!("flock {}: {error}", path.display())
            });
        }
        Ok(Self { _file: file, path })
    }
}

impl Drop for KernelLock {
    fn drop(&mut self) {
        // SAFETY: `_file` is still open; it closes after this returns.
        if unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) } != 0 {
            log::warn!("unlock {}: {}", self.path.display(), std::io::Error::last_os_error());
        }
    }
}

impl std::fmt::Debug for KernelLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelLock").field("path", &self.path).finish()
    }
}

/// What `kj` needs to boot the kernel and pick a caller, beyond the verb
/// itself.
pub struct KjRunArgs {
    pub config_dir: Option<PathBuf>,
    pub config_mounts: ConfigMounts,
    pub data_dir: Option<PathBuf>,
    pub rw_mounts: Vec<PathBuf>,
    /// `--as <name>`: the root character to act as. Omit when exactly one
    /// live root character exists.
    pub as_character: Option<String>,
    /// `--context <label|id>`: run the verb from another context instead of
    /// the caller's root context.
    pub context: Option<String>,
    /// `--json`: print the result's structured data instead of its message.
    pub json: bool,
    /// The verb and its arguments, e.g. `["character", "create", "bob"]`.
    pub argv: Vec<String>,
}

/// Offline `kj ledger allow|deny` would record an answer with no approval-delivery
/// worker running, so the next boot would retire it unexecuted; require a live server.
const LEDGER_ANSWER_REFUSAL: &str =
    "kj ledger allow/deny needs a running kernel — asks are answered on the running kernel \
     over SSH; start the service and answer there.";

fn refuses_ledger_answer(argv: &[String]) -> bool {
    argv.first().map(String::as_str) == Some("ledger")
        && matches!(argv.get(1).map(String::as_str), Some("allow") | Some("deny"))
}

/// Run one `kj` verb against a stopped kernel under the data-directory lock.
/// Refusal message when an offline `kj` turn hits an approval ask.
pub(crate) const OFFLINE_HOLD_REFUSAL: &str = "This kernel is running offline for one `kj` command, and nobody can answer an ask until it serves again; nothing ran.";

pub async fn run_kj(args: KjRunArgs) -> ExitCode {
    let resolved_data_dir = resolve_data_dir(args.data_dir.as_deref());
    let _lock = match KernelLock::acquire(&resolved_data_dir) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("kj: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Strip `--confirm` from argv here (matching `runtime/kj_builtin.rs`) so the dispatcher doesn't see it.
    let confirmed = kaijutsu_kernel::kj::parse::has_flag(&args.argv, &["--confirm"]);
    let mut argv = args.argv;
    kaijutsu_kernel::kj::parse::strip_flag(&mut argv, &["--confirm"]);

    if refuses_ledger_answer(&argv) {
        eprintln!("kj: {LEDGER_ANSWER_REFUSAL}");
        return ExitCode::FAILURE;
    }

    let auth_path = crate::auth_db::AuthDb::default_path();
    let shared = match crate::rpc::create_shared_kernel_with_auth_db(
        args.config_dir.as_deref(),
        &args.config_mounts,
        args.data_dir.as_deref(),
        Some(&auth_path),
        &args.rw_mounts,
        &[],
    )
    .await
    {
        Ok(shared) => shared,
        Err(e) => {
            eprintln!("kj: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Answers need a serving kernel's approval worker, and `kj ledger
    // allow|deny` is refused here, so a model turn this command drives
    // must not wait on an ask.
    shared.kernel.refuse_holds(OFFLINE_HOLD_REFUSAL);

    let exit = match resolve_caller(&shared, args.as_character.as_deref(), args.context.as_deref()) {
        Ok(mut caller) => {
            caller.confirmed = confirmed;
            dispatch_and_report(&shared, &caller, args.json, &argv).await
        }
        Err(e) => {
            eprintln!("kj: {e}");
            ExitCode::FAILURE
        }
    };

    match settle(&shared).await {
        Ok(()) => exit,
        Err(e) => {
            eprintln!("kj: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Resolve `--as`/`--context` to a [`KjCaller`]: a live root character, its
/// reviewer unset (a root confirms its own statements), joined to its root
/// context or the one named by `--context`. The session is registered as the
/// host's offline administration, which is not a verified `user` key.
pub fn resolve_caller(
    shared: &SharedKernel,
    as_character: Option<&str>,
    context: Option<&str>,
) -> Result<KjCaller, String> {
    let db = shared.kernel_db.lock();

    let character = match as_character {
        Some(name) => {
            let row = db
                .get_character_by_name(name)
                .map_err(|e| format!("could not read character '{name}': {e}"))?
                .ok_or_else(|| {
                    format!("no character named '{name}' — `kaijutsu-server list-characters` to see who exists")
                })?;
            if !row.root {
                return Err(format!("'{name}' is not a root character"));
            }
            if row.retired_at.is_some() {
                return Err(format!("'{name}' is retired"));
            }
            row
        }
        None => {
            let mut roots: Vec<_> = db
                .list_characters(false)
                .map_err(|e| format!("could not read characters: {e}"))?
                .into_iter()
                .filter(|row| row.root)
                .collect();
            match roots.len() {
                0 => {
                    return Err(
                        "no live root character — run `kaijutsu-server init --as <name> --key \
                         <pubkey-file>`"
                            .to_string(),
                    );
                }
                1 => roots.remove(0),
                _ => {
                    let names: Vec<&str> = roots.iter().map(|row| row.name.as_str()).collect();
                    return Err(format!(
                        "more than one live root character ({}) — pass --as <name>",
                        names.join(", ")
                    ));
                }
            }
        }
    };

    let root_ctx = character.root_ctx.ok_or_else(|| {
        format!(
            "{} has no root context yet — this kernel boot should have created one",
            character.name
        )
    })?;

    let session = SessionId::new();
    let mut caller = KjCaller::new(kaijutsu_kernel::invocation::Invocation::new(
        character.principal_id,
        Some(root_ctx),
        session,
    ));
    // The host's own `kj` is same-uid administration: whoever can run it can edit
    // the key database and the kernel's files, so it acts as the root it names.
    // That is a fact about the host, not a user key: nothing here registers a
    // key, so a read that asks for a verified key holder does not count it.
    shared.kernel.register_host_admin_session(session);

    if let Some(context_ref) = context {
        let resolved = kaijutsu_kernel::kj::refs::resolve_context_arg(Some(context_ref), &caller, &db)
            .map_err(|e| format!("--context {context_ref}: {e}"))?;
        caller.inv.context_id = Some(resolved);
    }

    Ok(caller)
}

/// Encode as JSON via `serde_json::to_string` so bare strings stay quoted.
fn print_json(value: serde_json::Value) {
    match serde_json::to_string(&value) {
        Ok(encoded) => println!("{encoded}"),
        Err(e) => eprintln!("kj: could not encode --json output: {e}"),
    }
}

/// Dispatch one verb and print its result: the message to stdout, or with
/// `--json`, the structured data. Errors go to stderr.
async fn dispatch_and_report(
    shared: &SharedKernel,
    caller: &KjCaller,
    json: bool,
    argv: &[String],
) -> ExitCode {
    match shared.kj_dispatcher.dispatch(argv, caller).await {
        KjResult::Ok { message, data, .. } => {
            if json {
                print_json(data.unwrap_or(serde_json::Value::Null));
            } else {
                println!("{message}");
            }
            ExitCode::SUCCESS
        }
        KjResult::Switch(context_id, message) => {
            if json {
                print_json(serde_json::json!({ "switched_to": context_id.to_hex() }));
            } else {
                println!("{message}");
            }
            ExitCode::SUCCESS
        }
        KjResult::Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
        // Direct dispatcher path uses kj's Latch confirmation; exit 2 matches `kj` builtin.
        KjResult::Latch { command, target, message } => {
            let target_line = if target.is_empty() { String::new() } else { format!("\nTarget: {target}") };
            let hint = kaijutsu_kernel::runtime::kj_builtin::confirm_hint(argv);
            eprintln!("{command}: confirmation required ({message}){target_line}\nTo confirm, use this kj command (shown in kaish): {hint}");
            ExitCode::from(2)
        }
    }
}

/// Wait until all admitted turns finish so `shutdown_runtime_worker` does not hard-interrupt them.
async fn await_turns_drained(shared: &SharedKernel) {
    if shared.kernel.turns_in_flight().is_empty() {
        return;
    }
    log::info!("kj: waiting for the admitted turn to finish before settling the kernel");
    while !shared.kernel.turns_in_flight().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Stop admission, await in-flight turns, shut down the worker, and checkpoint WAL.
pub(crate) async fn settle(shared: &SharedKernel) -> Result<(), String> {
    shared.shutdown.cancel();
    await_turns_drained(shared).await;
    let result = shared
        .kernel
        .shutdown_runtime_worker()
        .await
        .map_err(|e| format!("settling the kernel after the verb: {e}"));
    match shared.kernel_db.lock().checkpoint() {
        Ok((busy, _, _)) if busy != 0 => {
            log::warn!("kj: wal_checkpoint(TRUNCATE) busy; WAL left for next open");
        }
        Ok(_) => {}
        Err(e) => log::warn!("kj: wal_checkpoint failed: {e}"),
    }
    result
}

/// Default `RUST_LOG` directive (`warn` for `kj` so boot logs don't bury stdout; `info` otherwise).
pub fn default_log_directive(is_kj_subcommand: bool) -> &'static str {
    if is_kj_subcommand { "warn" } else { "info" }
}

#[cfg(test)]
mod default_log_directive_tests {
    use super::default_log_directive;

    #[test]
    fn kj_defaults_to_warn_everything_else_defaults_to_info() {
        assert_eq!(default_log_directive(true), "warn");
        assert_eq!(default_log_directive(false), "info");
    }
}

#[cfg(test)]
mod kernel_lock_tests {
    use super::KernelLock;

    /// A child process holds a copy of every descriptor from fork until exec.
    /// Such a copy must not keep the lock after its owner has dropped it.
    #[test]
    fn a_dropped_lock_is_free_while_a_copy_of_its_descriptor_lives() {
        let dir = tempfile::tempdir().unwrap();
        let lock = KernelLock::acquire(dir.path()).unwrap();
        // The same open file description a fork would share.
        let copy = lock._file.try_clone().unwrap();
        drop(lock);
        KernelLock::acquire(dir.path()).expect("the dropped lock is free");
        drop(copy);
    }
}
