//! System subcommand: what the kernel is doing right now.
//!
//! The operator's first question during an incident is "what is running?",
//! and until this existed the only way to answer it was to read the
//! journal. That is the wrong instrument: the log says what happened, not
//! what is happening, and it costs a search under time pressure.
//!
//! `status` answers it in one line; `ps` gives the roster. `quiesce` and
//! `resume` are the stopping pair, and they came second on purpose: a stop
//! is only safe to use if you can see whether it took effect.
//!
//! ## Quiesced means writes land and turns do not start
//!
//! Blocks, ledger answers and config edits are RPC → SQL → disk and inert
//! on their own, so quiesce never gates them. What stops is the kernel
//! acting: turns. Turns already running finish — cancellation is rc's
//! `shutdown` policy, not this. The flag is durable, because a stop that
//! did not outlive the process would not be one. See `docs/operating.md`.
//!
//! ## Kaijutsu's processes, not the host's
//!
//! `kj system ps` reports the kernel's own landscape: turns in flight and
//! the child processes kaijutsu spawned. It is not `ps(1)` and will never
//! grow into it — a seat inside the kernel has no business enumerating the
//! host, and kaijutsu shells shadow kaish's host-listing `ps` with this
//! view for exactly that reason.
//!
//! ## What "in flight" means
//!
//! A turn, not a request. The roster is the kernel's turn-liveness
//! registry — the same one `kj wait` reads — which covers a whole agentic
//! turn rather than any single model call. A context sitting in the gap
//! between a tool result and the next model block is still in flight, and
//! that is the honest answer: it is about to make another provider call.
//!
//! Elapsed runs from the FIRST mark, so an autonomous turn's clock starts
//! when it was requested rather than when a driver picked it up. Queue
//! time is delay worth seeing, not noise to hide.

use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;

use crate::kernel_db::storage_report::{human_bytes, scan_tables};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "system",
    about = "Inspect and control the running kernel.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct SystemArgs {
    #[command(subcommand)]
    command: SystemCommand,
}

#[derive(Subcommand, Debug)]
enum SystemCommand {
    /// Report whether the kernel is quiesced, how many turns are in flight,
    /// how many asks are waiting on their reviewers, database size, and
    /// process confinement status (`service/` vs `exec/`).
    Status {
        /// Also list the largest tables, by bytes. Reads every page of the
        /// database file on a separate connection, so it can take seconds
        /// on a large file; the default report does not.
        #[arg(long)]
        storage: bool,
    },
    /// List the kernel's own processes: turns in flight and the child
    /// processes kaijutsu spawned, longest-running first. Not the host's
    /// process table.
    Ps,
    /// Stop the kernel from starting turns. Writes keep landing and turns
    /// already running finish; only new turns are refused. The flag is
    /// durable, so it survives a restart until `resume` clears it.
    Quiesce {
        /// Name this hold. Use a unique reason for each deployment. The same
        /// performer must supply it to resume with --if-reason.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        reason: Option<String>,
        /// Fail even if this performer already holds the kernel for this reason.
        /// A different hold always fails and stays in place.
        #[arg(long)]
        if_running: bool,
    },
    /// Release this performer's hold. An unnamed hold needs no argument.
    Resume {
        /// Release only a current hold with this exact reason.
        #[arg(long)]
        if_reason: Option<String>,
        /// A person can recover by releasing any hold after checking its owner.
        #[arg(long, conflicts_with = "if_reason")]
        force: bool,
    },
}

/// How many tables `status --storage` lists.
const STORAGE_TABLES: usize = 8;

/// Render a duration the way a process table should: short, fixed-ish
/// width, and never more precision than the reader can use.
fn elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{}.{}s", secs, d.subsec_millis() / 100)
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_system(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::try_parse_cached::<SystemArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj system: {e}"));
            }
        };

        // The whole noun is gated, `ps` and `status` included. A seat doing
        // ordinary work has no business reading the kernel's process table,
        // and one that needs an answer drifts the question to a seat that
        // holds this capability.
        if let Err(denied) = self.require_cap(caller, crate::mcp::Capability::System, "system") {
            return denied;
        }

        match parsed.command {
            SystemCommand::Status { storage } => self.system_status(caller, storage).await,
            SystemCommand::Ps => self.system_ps(caller),
            SystemCommand::Quiesce { reason, if_running } => self.system_quiesce(caller, reason.as_deref(), if_running),
            SystemCommand::Resume { if_reason, force } => self.system_resume(caller, if_reason.as_deref(), force),
        }
    }

    /// Label and performer for a context, for display only: the performer
    /// is `None` for a context with no performer. A context the DB cannot
    /// describe is shown as `?` rather than hidden: a turn running on one
    /// is exactly the shape of a bug.
    fn describe_context(&self, id: kaijutsu_types::ContextId) -> (String, Option<String>) {
        let db = self.kernel_db().lock();
        match db.get_context(id) {
            Ok(Some(row)) => (row.label.unwrap_or_else(|| id.short()), row.performer.map(|p| db.name_for(p))),
            _ => (id.short(), Some("?".to_string())),
        }
    }

    async fn system_status(&self, caller: &KjCaller, storage: bool) -> KjResult {
        let turns = self.kernel().turns_in_flight();
        // One lock, both reads. The quiesce flag comes from disk every time:
        // status is what an operator checks to see whether a stop took, so a
        // cached answer would be the one thing it must not give.
        let (pending, quiesced) = {
            let db = self.kernel_db().lock();
            (db.list_pending_asks(), db.quiesce_state())
        };
        // Both reads fail loudly. An operator reads this line during an
        // incident, which is exactly when the database is most likely to be
        // unhappy — and "asks waiting on reviewers: 0" from a failed read is
        // the answer that gets someone to stop looking.
        let pending = match pending {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj system status: pending asks: {e}")),
        };
        let quiesced = match quiesced {
            Ok(q) => q,
            Err(e) => return KjResult::Err(format!("kj system status: quiesce flag: {e}")),
        };

        // Turns and asks are counted separately, never summed: a turn is
        // bounded by machine time and will end on its own, an ask is
        // bounded by reviewer action and will not.
        // The flag leads, because it changes what every other number means:
        // turns in flight on a quiesced kernel are the ones finishing, not
        // the ones starting.
        let mut lines = vec![match &quiesced {
            Some(q) => {
                let since = elapsed(std::time::Duration::from_millis(
                    now_unix_ms().saturating_sub(q.since_unix_ms),
                ));
                match q.reason.as_deref() {
                    Some(r) => format!("QUIESCED for {since} — no turns start. Reason: {r}"),
                    None => format!("QUIESCED for {since} — no turns start."),
                }
            }
            None => "running".to_string(),
        }];
        let owner = quiesced.as_ref().map(|q| self.kernel_db().lock().name_for(q.quiesced_by));
        if let Some(name) = &owner {
            lines.push(format!("held by: {name}"));
        }
        lines.push(format!("turns in flight: {}", turns.len()));
        lines.push(format!("asks waiting on reviewers: {}", pending.len()));

        // File size is two pragmas; take it under the lock like the reads
        // above. A failure is reported, not dropped: a missing number here
        // looks like a small database.
        let summary = match self.kernel_db().lock().storage_summary() {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj system status: storage: {e}")),
        };
        let mut db_line = format!(
            "database: {} ({} free)",
            human_bytes(summary.file_bytes),
            human_bytes(summary.freelist_bytes())
        );
        if let Some(wal) = summary.wal_bytes {
            db_line.push_str(&format!(", wal {}", human_bytes(wal)));
        }
        lines.push(db_line);
        let confinement = self.kernel().confinement().snapshot_telemetry();
        lines.extend(format_confinement_lines(&confinement));
        let mut storage_data = serde_json::json!({
            "file_bytes": summary.file_bytes,
            "page_size": summary.page_size,
            "freelist_pages": summary.freelist_pages,
            "freelist_bytes": summary.freelist_bytes(),
            "wal_bytes": summary.wal_bytes,
        });
        if storage {
            let Some(path) = summary.path.clone() else {
                return KjResult::Err("kj system status --storage: the database is not a file".into());
            };
            // The scan reads the whole file; keep it off the async workers
            // and off the shared connection.
            let started = std::time::Instant::now();
            let scanned = tokio::task::spawn_blocking(move || scan_tables(&path, STORAGE_TABLES)).await;
            let (method, tables) = match scanned {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => return KjResult::Err(format!("kj system status --storage: {e}")),
                Err(e) => return KjResult::Err(format!("kj system status --storage: scan task: {e}")),
            };
            lines.push(format!("largest tables ({}, scanned in {}):", method.as_str(), elapsed(started.elapsed())));
            for t in &tables {
                lines.push(match (t.bytes, t.rows) {
                    (Some(b), _) => format!("  {:<28} {}", t.name, human_bytes(b)),
                    (None, Some(r)) => format!("  {:<28} {r} rows", t.name),
                    (None, None) => format!("  {}", t.name),
                });
            }
            storage_data["scan_method"] = method.as_str().into();
            storage_data["tables"] = tables
                .iter()
                .map(|t| serde_json::json!({ "name": t.name, "bytes": t.bytes, "rows": t.rows }))
                .collect();
        }
        let data = serde_json::json!({
            "storage": storage_data,
            "confinement": confinement,
            "quiesced": quiesced.is_some(),
            "quiesced_by": quiesced.as_ref().map(|q| q.quiesced_by.to_hex()),
            "quiesced_by_name": owner,
            "quiesced_by_caller": quiesced.as_ref().is_some_and(|q| q.quiesced_by == caller.inv.actor_id),
            "quiesced_since_unix_ms": quiesced.as_ref().map(|q| q.since_unix_ms),
            "quiesce_reason": quiesced.as_ref().and_then(|q| q.reason.clone()),
            "turns_in_flight": turns.len(),
            "asks_pending": pending.len(),
        });
        KjResult::ok_ephemeral_with_data(lines.join("\n"), ContentType::Plain, data)
    }

    fn system_quiesce(&self, caller: &KjCaller, reason: Option<&str>, if_running: bool) -> KjResult {
        let db = self.kernel_db().lock();
        let actor = caller.inv.actor_id;
        let acquired = match db.set_quiesced(actor, reason) {
            Ok(value) => value,
            Err(e) => return KjResult::Err(format!("kj system quiesce: {e}")),
        };
        if !acquired {
            match db.quiesce_state() {
                Ok(Some(q)) if !if_running && q.quiesced_by == actor && q.reason.as_deref() == reason => {}
                Ok(Some(q)) => return KjResult::Err(format!(
                    "kj system quiesce: already held by {}. Check `kj system status`.", db.name_for(q.quiesced_by)
                )),
                Ok(None) => return KjResult::Err("kj system quiesce: hold changed while acquiring. Check `kj system status`.".into()),
                Err(e) => return KjResult::Err(format!("kj system quiesce: {e}")),
            }
        }
        drop(db);

        // Turns already running are untouched — naming them is the honest
        // answer to "did that stop everything?", which is no.
        let running = self.kernel().turns_in_flight().len();
        let mut line = if !acquired {
            "already quiesced with the same hold".to_string()
        } else {
            "quiesced — no new turns start".to_string()
        };
        if running > 0 {
            line.push_str(&format!(
                " ({running} turn(s) already running will finish; `kj system ps` lists them)"
            ));
        }
        KjResult::ok_ephemeral_with_data(
            line,
            ContentType::Plain,
            serde_json::json!({ "quiesced": true, "was_quiesced": !acquired, "turns_in_flight": running }),
        )
    }

    fn system_resume(&self, caller: &KjCaller, reason: Option<&str>, force: bool) -> KjResult {
        let db = self.kernel_db().lock();
        let actor = caller.inv.actor_id;
        let cleared = if force {
            match db.get_character(actor) {
                Ok(Some(sheet)) if sheet.is_live_root() => db.clear_quiesced(),
                Ok(_) => return KjResult::Err("kj system resume: only a person can use --force".into()),
                Err(e) => return KjResult::Err(format!("kj system resume: {e}")),
            }
        } else {
            db.clear_quiesced_if(actor, reason)
        };
        let cleared = match cleared {
            Ok(value) => value,
            Err(e) => return KjResult::Err(format!("kj system resume: {e}")),
        };
        if !cleared && !force {
            match db.quiesce_state() {
                Ok(None) if reason.is_none() => {}
                Ok(None) => return KjResult::Err("kj system resume: no current hold".into()),
                Ok(Some(q)) => return KjResult::Err(format!(
                    "kj system resume: held by {}. Check `kj system status` and use --if-reason for a named hold.", db.name_for(q.quiesced_by)
                )),
                Err(e) => return KjResult::Err(format!("kj system resume: {e}")),
            }
        }
        drop(db);
        let line = if cleared {
            "resumed — turns start again"
        } else {
            "already running; nothing to resume"
        };
        KjResult::ok_ephemeral_with_data(
            line.to_string(),
            ContentType::Plain,
            serde_json::json!({ "quiesced": false, "was_quiesced": cleared }),
        )
    }

    fn system_ps(&self, _caller: &KjCaller) -> KjResult {
        self.system_ps_inner()
    }

    fn system_ps_inner(&self) -> KjResult {
        let mut lines = vec![format!(
            "{:<6} {:<10} {:<20} {:<12} {:>8}  {}",
            "KIND", "ID", "CONTEXT", "PERFORMER", "ELAPSED", "DETAIL"
        )];
        let mut rows: Vec<serde_json::Value> = Vec::new();

        for (id, age) in self.kernel().turns_in_flight() {
            let (label, performer) = self.describe_context(id);
            lines.push(format!(
                "{:<6} {:<10} {:<20} {:<12} {:>8}  {}",
                "turn",
                id.short(),
                label,
                performer.as_deref().unwrap_or("-"),
                elapsed(age),
                "-"
            ));
            rows.push(serde_json::json!({
                "kind": "turn",
                "id": id.to_string(),
                "context": label,
                "performer": performer,
                "elapsed_ms": age.as_millis() as u64,
            }));
        }

        let summaries = match self.kernel().shell_operations().summary_by_context() {
            Ok(summaries) => summaries,
            Err(e) => return KjResult::Err(format!("kj system ps: {e}")),
        };
        for context_id in summaries.keys() {
            let (label, performer) = self.describe_context(*context_id);
            let operations = match self.kernel().shell_operations().list_for_context(*context_id) {
                Ok(operations) => operations,
                Err(e) => return KjResult::Err(format!("kj system ps: {e}")),
            };
            for operation in operations.into_iter().filter(|operation| operation.completed_at.is_none()) {
                let age = std::time::Duration::from_millis(now_unix_ms().saturating_sub(operation.created_at as u64));
                lines.push(format!(
                    "operation {}  {}  {}  {}  {}",
                    operation.receipt.operation_id, label, performer.as_deref().unwrap_or("-"), elapsed(age), operation.source
                ));
                rows.push(serde_json::json!({
                    "kind": "operation", "id": operation.receipt.operation_id,
                    "job_id": operation.receipt.job_id, "ask_id": operation.receipt.ask_id,
                    "context": label, "performer": performer,
                    "elapsed_ms": age.as_millis() as u64, "command": operation.source,
                }));
            }
        }

        if rows.is_empty() {
            lines.push("(nothing running)".to_string());
        }

        KjResult::ok_ephemeral_with_data(
            lines.join("\n"),
            ContentType::Plain,
            serde_json::Value::Array(rows),
        )
    }
}

// Verb class: kj/effect.rs
impl Classify for SystemArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for SystemCommand {
    fn effect(&self) -> Effect {
        match self {
            SystemCommand::Status { .. } | SystemCommand::Ps => Effect::Read,
            SystemCommand::Quiesce { .. } | SystemCommand::Resume { .. } => Effect::Write,
        }
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_confinement_lines(telemetry: &kaijutsu_confinement::ConfinementTelemetry) -> Vec<String> {
    let status = &telemetry.status;
    let mut lines = Vec::new();
    match status.kind {
        kaijutsu_confinement::BackendKind::CgroupV2 => {
            let ctrls = if status.controllers.is_empty() {
                "none".to_string()
            } else {
                status.controllers.join(", ")
            };
            let anchor = status.anchor_path.as_deref().unwrap_or("-");
            lines.push(format!("confinement: cgroup-v2 (controllers: {ctrls}; anchor: {anchor})"));
        }
        kaijutsu_confinement::BackendKind::ProcessPriority => {
            match status.degraded_reason.as_deref() {
                Some(reason) => lines.push(format!("confinement: process-priority (degraded: {reason})")),
                None => lines.push("confinement: process-priority".to_string()),
            }
        }
    }
    for (name, stats) in [("service", &telemetry.service), ("exec", &telemetry.exec)] {
        if let Some(s) = stats {
            let mut parts = Vec::new();
            if let Some(u) = s.cpu_usage_usec {
                match (s.cpu_nr_throttled, s.cpu_throttled_usec) {
                    (Some(nr), Some(tu)) => parts.push(format!("cpu {u}us (throttled {nr}/{tu}us)")),
                    _ => parts.push(format!("cpu {u}us")),
                }
            }
            if let Some(cur) = s.memory_current {
                let mut mem = format!("mem {}", human_bytes(cur));
                let mut details = Vec::new();
                if let Some(peak) = s.memory_peak {
                    details.push(format!("peak {}", human_bytes(peak)));
                }
                if let Some(kills) = s.memory_oom_kills {
                    details.push(format!("oom_kill {kills}"));
                }
                if !details.is_empty() {
                    mem.push_str(&format!(" ({})", details.join(", ")));
                }
                parts.push(mem);
            }
            if let Some(cur) = s.pids_current {
                match s.pids_peak {
                    Some(peak) => parts.push(format!("pids {cur}/{peak}")),
                    None => parts.push(format!("pids {cur}")),
                }
            }
            if s.io_rbytes.is_some() || s.io_wbytes.is_some() {
                let r = s.io_rbytes.map(human_bytes).unwrap_or_else(|| "-".to_string());
                let w = s.io_wbytes.map(human_bytes).unwrap_or_else(|| "-".to_string());
                parts.push(format!("io r={r} w={w}"));
            }
            if s.psi_cpu_some_avg10.is_some()
                || s.psi_memory_some_avg10.is_some()
                || s.psi_io_some_avg10.is_some()
            {
                let cpu = s.psi_cpu_some_avg10.map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".to_string());
                let mem = s.psi_memory_some_avg10.map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".to_string());
                let io = s.psi_io_some_avg10.map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".to_string());
                parts.push(format!("psi cpu={cpu} mem={mem} io={io}"));
            }
            if parts.is_empty() {
                lines.push(format!("  {name}: (no stats)"));
            } else {
                lines.push(format!("  {name}: {}", parts.join(", ")));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;

    async fn system(d: &super::KjDispatcher, caller: &super::KjCaller, args: &[&str]) -> super::KjResult {
        let argv = std::iter::once("system").chain(args.iter().copied()).map(String::from).collect::<Vec<_>>();
        d.dispatch(&argv, caller).await
    }

    #[tokio::test]
    async fn deployment_holds_refuse_a_second_stop_and_a_stale_or_foreign_release() {
        let d = test_dispatcher().await;
        let owner = test_caller();
        let other = owner.clone().with_actor(test_caller().inv.actor_id, None);
        let acquire = ["quiesce", "--if-running", "--reason", "deploy-1"];
        let release = ["resume", "--if-reason", "deploy-1"];
        let held = system(&d, &owner, &acquire).await;
        assert!(held.is_ok(), "{held:?}");
        assert!(!system(&d, &owner, &acquire).await.is_ok());
        assert!(!system(&d, &other, &["quiesce", "--reason", "deploy-2"]).await.is_ok());
        assert!(!system(&d, &other, &release).await.is_ok());
        assert!(!system(&d, &owner, &["resume"]).await.is_ok());
        let state = d.kernel_db().lock().quiesce_state().unwrap().unwrap();
        assert_eq!(state.quiesced_by, owner.inv.actor_id);
        for (caller, expected) in [(&other, false), (&owner, true)] {
            let super::KjResult::Ok { data: Some(data), .. } = system(&d, caller, &["status"]).await else { panic!("status") };
            assert_eq!(data["quiesced_by_caller"], expected);
        }
        assert_eq!(state.reason.as_deref(), Some("deploy-1"));
        assert!(system(&d, &owner, &release).await.is_ok());
        assert!(!system(&d, &owner, &release).await.is_ok());
        assert!(system(&d, &owner, &["quiesce", "--reason", "deploy-2"]).await.is_ok());
        assert!(!system(&d, &owner, &release).await.is_ok());
        assert!(!system(&d, &other, &["resume", "--force", "--if-reason", "deploy-1"]).await.is_ok());
        assert_eq!(d.kernel_db().lock().quiesce_state().unwrap().unwrap().reason.as_deref(), Some("deploy-2"));
        assert!(!system(&d, &other, &["resume", "--force"]).await.is_ok());
        let person = test_caller().with_actor(root_character(&d), None);
        assert!(system(&d, &person, &["resume", "--force"]).await.is_ok());
        assert!(d.kernel_db().lock().quiesce_state().unwrap().is_none());
    }

    #[tokio::test]
    async fn status_reports_database_size_and_storage_lists_tables_on_request() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let super::KjResult::Ok { message, data: Some(data), .. } = system(&d, &caller, &["status"]).await else {
            panic!("status")
        };
        assert!(message.contains("database: "), "{message}");
        assert!(data["storage"]["file_bytes"].as_u64().unwrap() > 0, "{data}");
        assert!(data["storage"].get("tables").is_none(), "default status must not scan: {data}");

        let super::KjResult::Ok { message, data: Some(data), .. } = system(&d, &caller, &["status", "--storage"]).await else {
            panic!("status --storage")
        };
        assert!(message.contains("largest tables (dbstat"), "{message}");
        let tables = data["storage"]["tables"].as_array().unwrap();
        assert!(!tables.is_empty() && tables[0]["bytes"].as_u64().unwrap() > 0, "{data}");
    }

    #[test]
    fn status_help_names_the_storage_flag() {
        let help = super::super::effect::render_help(&["system".into(), "status".into(), "--help".into()]).unwrap();
        assert!(help.contains("--storage"), "{help}");
        assert!(help.contains("confinement"), "{help}");
    }

    #[tokio::test]
    async fn status_reports_confinement_in_text_and_json() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let super::KjResult::Ok { message, data: Some(data), .. } = system(&d, &caller, &["status"]).await else {
            panic!("status")
        };
        assert!(message.contains("confinement: process-priority (degraded: noop for tests)"), "{message}");
        assert_eq!(data["confinement"]["status"]["kind"], "ProcessPriority");
        assert_eq!(data["confinement"]["status"]["degraded_reason"], "noop for tests");
        assert!(data["confinement"]["service"].is_null(), "{data}");
        assert!(data["confinement"]["exec"].is_null(), "{data}");
    }

    #[test]
    fn format_confinement_lines_renders_cgroup_v2_stats() {
        let telemetry = kaijutsu_confinement::ConfinementTelemetry {
            status: kaijutsu_confinement::BackendStatus {
                kind: kaijutsu_confinement::BackendKind::CgroupV2,
                degraded_reason: None,
                anchor_path: Some("/sys/fs/cgroup/example.scope".to_string()),
                controllers: vec!["cpu".into(), "memory".into(), "io".into(), "pids".into()],
            },
            service: Some(kaijutsu_confinement::CgroupStats {
                cpu_usage_usec: Some(5000),
                memory_current: Some(2 * 1024 * 1024),
                memory_peak: Some(4 * 1024 * 1024),
                memory_oom_kills: Some(0),
                pids_current: Some(5),
                pids_peak: Some(8),
                ..Default::default()
            }),
            exec: Some(kaijutsu_confinement::CgroupStats {
                cpu_usage_usec: Some(9000),
                cpu_nr_throttled: Some(2),
                cpu_throttled_usec: Some(300),
                memory_current: Some(16 * 1024 * 1024),
                memory_peak: Some(32 * 1024 * 1024),
                memory_oom_kills: Some(1),
                io_rbytes: Some(4 * 1024 * 1024),
                io_wbytes: Some(8 * 1024 * 1024),
                pids_current: Some(3),
                pids_peak: Some(7),
                psi_cpu_some_avg10: Some(1.25),
                psi_memory_some_avg10: Some(0.50),
                psi_io_some_avg10: Some(0.0),
            }),
        };
        let lines = super::format_confinement_lines(&telemetry).join("\n");
        assert!(lines.contains("confinement: cgroup-v2 (controllers: cpu, memory, io, pids; anchor: /sys/fs/cgroup/example.scope)"), "{lines}");
        assert!(lines.contains("  service: cpu 5000us, mem 2.0 MiB (peak 4.0 MiB, oom_kill 0), pids 5/8"), "{lines}");
        assert!(lines.contains("  exec: cpu 9000us (throttled 2/300us), mem 16.0 MiB (peak 32.0 MiB, oom_kill 1), pids 3/7, io r=4.0 MiB w=8.0 MiB, psi cpu=1.25 mem=0.50 io=0.00"), "{lines}");
    }

    #[tokio::test]
    async fn a_hold_names_the_performer_in_status_and_on_conflict() {
        let d = test_dispatcher().await;
        let actor = root_character(&d);
        let owner = test_caller().with_actor(actor, None);
        let other = test_caller();
        let name = d.kernel_db().lock().name_for(actor);
        assert!(system(&d, &owner, &["quiesce", "--reason", "maintenance"]).await.is_ok());
        let super::KjResult::Ok { message, data: Some(data), .. } = system(&d, &other, &["status"]).await else {
            panic!("status")
        };
        assert!(message.contains(&name), "{message}");
        assert_eq!(data["quiesced_by_name"], name);
        assert_eq!(data["quiesced_by"], actor.to_hex());
        for args in [["quiesce"], ["resume"]] {
            let conflict = system(&d, &other, &args).await;
            assert!(!conflict.is_ok());
            assert!(conflict.message().contains(&name), "{conflict:?}");
        }
    }

    #[tokio::test]
    async fn manual_quiesce_with_no_reason_needs_the_original_principal_to_resume() {
        let d = test_dispatcher().await;
        let owner = test_caller();
        let other = test_caller();
        assert!(system(&d, &owner, &["quiesce"]).await.is_ok());
        assert!(system(&d, &owner, &["quiesce"]).await.is_ok());
        assert!(!system(&d, &other, &["quiesce"]).await.is_ok());
        assert!(!system(&d, &other, &["resume"]).await.is_ok());
        assert!(system(&d, &owner, &["resume"]).await.is_ok());
        assert!(system(&d, &owner, &["resume"]).await.is_ok());
    }

    #[tokio::test]
    async fn deployment_help_names_the_conditional_commands() {
        let d = test_dispatcher().await;
        for (verb, flag) in [("quiesce", "--if-running"), ("resume", "--if-reason"), ("resume", "--force")] {
            let help = system(&d, &test_caller(), &[verb, "--help"]).await;
            println!("{}", help.message());
            assert!(help.message().contains(flag));
        }
    }

    /// `kj system ps` names each turn's context and its performer, in the
    /// text and the JSON.
    #[tokio::test]
    async fn ps_names_the_performer_of_a_turn() {
        let d = test_dispatcher().await;
        let performer = seed_test_performer(&d.kernel_db().lock());
        let context = register_rooted_context(&d, Some("ps-lane"), performer);
        let _lease = d.kernel().turns().begin(context);
        let result = d.dispatch(&["system".to_string(), "ps".to_string()], &test_caller()).await;
        let crate::kj::KjResult::Ok { message, data: Some(serde_json::Value::Array(rows)), .. } = result else {
            panic!("expected rows, got {result:?}");
        };
        assert!(message.contains("PERFORMER") && !message.contains("TYPE"), "{message}");
        assert!(message.contains("ps-lane") && message.contains(TEST_PERFORMER), "{message}");
        let row = rows.iter().find(|r| r["context"] == "ps-lane").expect("the turn row");
        assert_eq!(row["performer"], TEST_PERFORMER);
    }
}
