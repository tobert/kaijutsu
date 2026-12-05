//! Context subcommands: list, info, switch, create, set, log, archive, retag.

use clap::{Args, Parser, Subcommand};
use kaijutsu_types::{BlockId, ContentType, ContextId, ContextState, PrincipalId};

use crate::kernel_db::{ContextRow, ContextShellRow, DemoteOutcome, GovernedAct, PromoteOutcome, KernelDb, KernelDbError, KernelDbResult};

use super::format::{
    ContextBound, format_context_table, format_context_tree, format_fork_lineage,
};
use super::refs::{parse_context_ref, resolve_context_ref};
use super::{boxed, clap_help_for, KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "context",
    visible_alias = "ctx",
    about = "Inspect, navigate, and manage contexts",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct ContextArgs {
    #[command(subcommand)]
    command: ContextCommand,
}

/// Settable context configuration shared by `create` and `set`, flattened into
/// both clap variants. Mirrors [`ContextConfig`] (the internal apply struct).
#[derive(Args, Debug, Default)]
pub(crate) struct ContextConfigArgs {
    /// Stored legacy prompt value; not included in model instructions. Use rc instruction blocks
    #[arg(long = "system-prompt")]
    system_prompt: Option<String>,
    /// Working directory for the context's shell: an existing absolute
    /// directory. `create` defaults to the current context's cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Set an env var as KEY=VALUE. Repeat the flag for more than one
    #[arg(long)]
    env: Vec<String>,
    /// Bind a guardian character directly to this context. Takes effect
    /// immediately on live contexts and overrides performer/senpai defaults.
    #[arg(long, value_name = "CHARACTER")]
    guardian: Option<String>,
}

impl ContextConfigArgs {
    /// Config that sets only the working directory.
    pub(crate) fn with_cwd(cwd: Option<String>) -> Self {
        Self { cwd, ..Self::default() }
    }
}

impl From<ContextConfigArgs> for ContextConfig {
    fn from(a: ContextConfigArgs) -> Self {
        ContextConfig {
            system_prompt: a.system_prompt,
            cwd_spec: a.cwd,
            env_spec: a.env,
            egress: None,
            guardian_spec: a.guardian.map(Some),
        }
    }
}

#[derive(Subcommand, Debug)]
enum ContextCommand {
    /// Create a context performed by a character: `kj context create coder`.
    /// Uses `--name` or `<name>` (`-2`, `-3`, ... if taken), runs the
    /// character's rc directory, and copies its `model`. Requires a live character
    /// caller and operator; a senpai without operator creates only kohai (a
    /// character whose rc directory is `kohai`).
    #[command(alias = "new")]
    Create {
        /// The live character that performs the new context. Its senpai's
        /// character reviews its asks. Names come from `kj character list`
        character: String,
        /// Label of the new context. Default: the character's name, or the
        /// first free `<name>-2`, `<name>-3`, ... when a live context holds
        /// it. Refuses when a live context holds the label you give
        #[arg(long, short = 'n')]
        name: Option<String>,
        /// Context the new one is created from, for provenance only.
        /// Defaults to the current context
        #[arg(long, short = 'p')]
        parent: Option<String>,
        /// The context the new one answers to. Defaults to the current
        /// context; another context needs the caller to be its character or
        /// its lineage root
        #[arg(long)]
        senpai: Option<String>,
        /// With --cwd: if the kernel cannot use that directory when the
        /// create runs, create as if --cwd were not given and say why. A
        /// create held for approval checks when it runs
        #[arg(long = "cwd-optional", requires = "cwd")]
        cwd_optional: bool,
        #[command(flatten)]
        config: Box<ContextConfigArgs>,
    },
    /// List active contexts, the fork DAG with --tree, or with --senpai the
    /// live contexts that answer to one context.
    #[command(alias = "ls")]
    List {
        /// Render the fork DAG as a tree
        #[arg(long, short = 't')]
        tree: bool,
        /// List the live contexts that answer to this context, including when
        /// it is archived (the way to find contexts stranded under an
        /// archived senpai). `.` names the current context; ids and labels
        /// come from `kj context list`
        #[arg(long, value_name = "CONTEXT", conflicts_with = "tree")]
        senpai: Option<String>,
    },
    /// Show a context's metadata (default: current; alias: `show`).
    /// Includes identity, slots, turn/gate state, kohai, lineage, loadout, rc
    /// run/track, environment, and token usage.
    #[command(visible_alias = "show")]
    Info {
        /// Context to show. Defaults to the current context. Accepts `.`,
        /// `.senpai`, a label, or an id as `kj context list` prints it.
        context: Option<String>,
    },
    /// List a context's model turns, newest first: who performed each, which
    /// model answered, how it ended, and the provider's token counts
    /// (default: current).
    Turns {
        /// Context whose turns to list. Defaults to the current context.
        /// Ids and labels come from `kj context list`.
        context: Option<String>,
        /// Show at most this many turns
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show the system instructions and runtime facts used for this context's
    /// next model turn (default: current).
    Prompt {
        /// Context whose system prompt to render. Defaults to the current
        /// context. Ids and labels come from `kj context list`.
        context: Option<String>,
    },
    /// Print the current context.
    Current,
    /// Switch the session to another context.
    #[command(alias = "sw")]
    Switch {
        /// Context to switch to. Ids and labels come from `kj context list`.
        context: String,
    },
    /// Get-or-create the well-known "scratch" context.
    #[command(alias = "self")]
    Scratch,
    /// Re-run the `create` rc lifecycle on a context left with no usable
    /// loadout — the repair for a create-time rc failure (default: current).
    /// Refuses a context that already has a loadout.
    Rebind {
        /// Context to repair. Defaults to the current context. Ids and
        /// labels come from `kj context list`.
        context: Option<String>,
    },
    /// Apply settable config to an existing context (default: current), or
    /// move it under another senpai with --senpai.
    Set {
        /// Context to update. Defaults to the current context. Ids and
        /// labels come from `kj context list`.
        context: Option<String>,
        /// Add a host this context's curl may reach: a DNS name, a loopback
        /// literal (localhost, 127.0.0.1, or the IPv6 loopback address), or
        /// * for every host. Repeat the flag for more than one
        #[arg(long, value_name = "HOST")]
        egress_allow: Vec<String>,
        /// Remove a host from this context's egress list. Repeat the flag
        /// for more than one
        #[arg(long, value_name = "HOST")]
        egress_deny: Vec<String>,
        /// Move this context under another senpai: the context it answers to
        /// from now on. The character of its senpai, or its lineage root, may
        /// move it; the caller must also be the new senpai's character or its
        /// lineage root. Refuses while the context or a context below it has
        /// pending asks, a move that would close a cycle, a root console, a
        /// judge shadow, an archived senpai, and a senpai whose character is
        /// retired. Needs the operator capability. One act per call: it
        /// conflicts with every other `set` option
        #[arg(
            long,
            value_name = "CONTEXT",
            conflicts_with_all = ["egress_allow", "egress_deny", "system_prompt", "cwd", "env", "guardian", "no_guardian"]
        )]
        senpai: Option<String>,
        /// Clear this context's explicit guardian character (falls back to
        /// performer or senpai default).
        #[arg(long = "no-guardian", conflicts_with = "guardian")]
        no_guardian: bool,
        #[command(flatten)]
        config: ContextConfigArgs,
    },
    /// Remove an env var from a context.
    Unset {
        /// Context to update. Defaults to the current context. Ids and
        /// labels come from `kj context list`.
        context: Option<String>,
        /// Env var key to remove
        #[arg(long)]
        env: Option<String>,
    },
    /// Show fork lineage from a context up to root (default: current).
    Log {
        /// Context to show lineage for. Defaults to the current context.
        /// Ids and labels come from `kj context list`.
        context: Option<String>,
    },
    /// Rename a context — set its label (default: current). Refuses a label
    /// another context already holds; *moving* a label between contexts is
    /// `retag` (latched).
    Rename {
        /// New label
        name: String,
        /// Context to rename (default: current)
        #[arg(long, short = 'c')]
        context: Option<String>,
    },
    /// Replace a context with a fresh successor (default: the current
    /// context). The successor is created from the same parent for the same
    /// character, with the character's model and slots read fresh and the
    /// predecessor's senpai, and copies the system prompt, workspace,
    /// env, and cwd, then runs the `create` rc lifecycle. `ROTATED_FROM`
    /// names the predecessor by id. When the successor has a loadout, it takes
    /// the label and the ring seat, and the predecessor is archived after its
    /// `archive` rc lifecycle runs, with its judge shadows. A rotation asked
    /// for from the context's own running turn finishes when that turn ends:
    /// the turn gets one more call offering only `done`, then the archive
    /// lifecycle runs and the same commit lands. The predecessor's live kohai
    /// then answer to the successor, and its archived kohai keep the
    /// predecessor as their senpai. The senpai's
    /// character, the lineage root, or the context's own character may
    /// rotate. Rotating a character's handoff log points the character at the
    /// successor. The output ends with both contexts' full ids on one line.
    Rotate {
        /// Context to rotate. Defaults to the current context. Ids and
        /// labels come from `kj context list`.
        context: Option<String>,
        /// Carry the conversation into the successor, without the
        /// predecessor's system instructions: the successor's create
        /// lifecycle writes fresh ones. Sets `ROTATED_MIGRATED=1`.
        #[arg(long)]
        migrate: bool,
        /// With --migrate, drop bulk from the carried conversation, as
        /// `kj fork --drop` does: `images`, `thinking`, `tool_results`, or
        /// `mcp:<server>`, comma-separated or repeated. Defaults to
        /// `images,tool_results,thinking`; `none` carries everything
        #[arg(long, value_delimiter = ',', requires = "migrate")]
        drop: Vec<String>,
        /// Carry a summary and the recent conversation into the successor,
        /// not the whole conversation, without the predecessor's system
        /// instructions: the successor's create lifecycle writes fresh ones.
        /// The summary covers everything before the last `--keep` turns,
        /// written by the context's `distill` slot under
        /// `/config/rc/<rc dir>/rotation.md` when the character's rc
        /// directory has one, else `/config/kernel/continuation.md`. Those
        /// turns come over as native user and model text, without tool
        /// calls, tool results, thinking, or file blocks; a note counts what
        /// was left out and names the files those turns named. Sets
        /// `ROTATED_MIGRATED=1`. Refuses, leaving the context live, when the
        /// summary fails.
        #[arg(long, conflicts_with_all = ["migrate", "drop"])]
        compact: bool,
        /// With --compact, how many of the most recent turns to carry
        /// (default 6, at least 1).
        #[arg(long, requires = "compact", value_parser = clap::value_parser!(u64).range(1..))]
        keep: Option<u64>,
        /// Carry a handoff brief into the successor context as a system
        /// notification and set `ROTATED_HANDOFF=1` (so create rc skips the
        /// predecessor prose tail). Useful when a context rotates itself with
        /// a focused brief for the next stretch instead of carrying history.
        #[arg(long, conflicts_with_all = ["migrate", "drop", "compact", "keep"])]
        handoff: Option<String>,
    },
    /// Archive a context, retaining its history. Requires --confirm. From
    /// the live senpai context you play, you may archive a direct kohai
    /// without the operator capability, except a console or a shadow.
    /// Other targets and --children require operator or a live root
    /// character, plus authority over the target. Judge shadows are archived
    /// with their source; other children stay live. Restore with
    /// `kj context promote <id>`.
    /// The context's `archive` rc lifecycle runs first, while it is still
    /// live; a failing script is recorded and the archive still commits.
    Archive {
        /// Context to archive. Ids and labels come from `kj context list`.
        /// With `--children`, the parent whose children are archived
        /// (default: current).
        context: Option<String>,
        /// Archive the context's live children instead of the context,
        /// each through its own `archive` lifecycle.
        #[arg(long)]
        children: bool,
        /// With `--children`, archive only children this character performs,
        /// such as `"$KJ_CHARACTER"` in an rc script.
        #[arg(long, value_name = "CHARACTER", requires = "children")]
        performer: Option<String>,
    },
    /// Conclude a context: move it from active to recent so it stops warming at startup.
    #[command(alias = "done")]
    Conclude {
        /// Context to conclude. Does not recurse into children. Ids and
        /// labels come from `kj context list`.
        context: String,
    },
    /// Restore an archived or recent context to active.
    Promote {
        /// Context to promote. An archived context (reachable by full id)
        /// is resurrected, unless its senpai is archived: promote the senpai
        /// first, or move the context under a live senpai with `kj context
        /// set <ctx> --senpai <ctx>`. Ids and labels come from `kj context
        /// list`.
        context: String,
    },
    /// Move a context one step down the demote ladder (promoted -> active -> recent -> archived).
    Demote {
        /// Context to push one step down the ladder. Ids and labels come
        /// from `kj context list`.
        context: String,
    },
    /// Mark a context paused (advisory state).
    Pause {
        /// Context to pause. Ids and labels come from `kj context list`.
        context: String,
    },
    /// Clear the paused flag on a context.
    Resume {
        /// Context to resume. Ids and labels come from `kj context list`.
        context: String,
    },
    /// Move a label to a different context (latched).
    Retag {
        /// Label to move. Taken from whichever context currently holds it,
        /// if any.
        label: String,
        /// Context to give the label to. Ids and labels come from
        /// `kj context list`.
        context: String,
    },
    /// Set or clear the sliding-window hydration policy (`[0, marker] + last N` blocks).
    Hydrate {
        /// Context whose hydration window to set or clear. Defaults to the
        /// current context. Ids and labels come from `kj context list`.
        context: Option<String>,
        /// Keep the last N blocks as the sliding tail (with the pinned prefix).
        #[arg(long)]
        window: Option<u32>,
        /// Pin the prefix end at this block key (default: the current tail).
        #[arg(long)]
        mark: Option<String>,
        /// Remove the hydration window so turns hydrate the full history again.
        #[arg(long, conflicts_with_all = ["window", "mark"])]
        clear: bool,
    },
    /// The control vectors the context sends with each turn on a council
    /// backend: `kj context control add|rm|list|clear`. A change applies at
    /// the next turn, and a fork copies the list.
    #[command(subcommand)]
    Control(super::context_control::ContextControlCommand),
}

/// Settable context configuration shared by `create` and `set`.
///
/// These are the knobs that can be applied to an existing context row:
/// system prompt, working directory, and an env var. `create` reuses the
/// same surface so a context can be born fully configured (fork-parity)
/// instead of needing a follow-up `kj context set`.
#[derive(Default)]
struct ContextConfig {
    system_prompt: Option<String>,
    cwd_spec: Option<String>,
    env_spec: Vec<String>,
    egress: Option<EgressAssignment>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(name))` = bind to character `name`.
    guardian_spec: Option<Option<String>>,
}

/// A validated, authority-checked `--egress-allow`/`--egress-deny` change,
/// applied inside [`KjDispatcher::apply_context_config`]'s transaction. Hosts
/// are already normalized (`kernel_db::validate_egress_host`) by the time
/// this is built.
struct EgressAssignment {
    allow: Vec<String>,
    deny: Vec<String>,
    caller_actor: kaijutsu_types::PrincipalId,
}

/// How a new context row gets its performer, senpai and slots.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CharacterPlacement {
    /// The context has no performer (a handoff log, scratch) and answers to
    /// `senpai`.
    Senpai(ContextId),
    /// The context is new, performed by `performer`, under
    /// `senpai`, with the character's model and slots copied fresh (a
    /// created context, or a judge shadow under its seat).
    Start { performer: kaijutsu_types::PrincipalId, senpai: Option<ContextId> },
    /// The context is a shadow performed by `performer` under `senpai`, with
    /// the slots copied fresh and its `model` slot taken from the
    /// character's slot of `model_role`.
    Shadow { performer: kaijutsu_types::PrincipalId, senpai: ContextId, model_role: &'static str },
    /// The context is the successor of `predecessor`: its character, with
    /// the character's model and slots copied fresh and the predecessor's senpai.
    Rotate { predecessor: ContextId },
}

/// Insert a new context only while its model approval assignment is valid.
/// The check follows insertion within one database transaction so a retirement
/// or a senpai move cannot leave a visible self-reviewed model context.
fn insert_new_context_checked(db: &KernelDb, row: &ContextRow, placement: CharacterPlacement) -> KernelDbResult<()> {
    db.in_transaction(|db| insert_new_context_rows(db, row, placement))
}

/// `name` when no live context holds it, else `<name>-2`, `-3`, … the first
/// free one. Live contexts only: an archived holder frees its label.
pub(crate) fn first_free_label(db: &KernelDb, name: &str) -> KernelDbResult<String> {
    if db.find_context_by_label(name)?.is_none() {
        return Ok(name.to_string());
    }
    let mut n = 2u32;
    loop {
        let candidate = format!("{name}-{n}");
        if db.find_context_by_label(&candidate)?.is_none() {
            return Ok(candidate);
        }
        n += 1;
    }
}

/// The body of [`insert_new_context_checked`], for a caller that already
/// holds a transaction and writes more rows in it. A context that starts or
/// continues a character must be reviewed by someone other than that
/// character, except a context a person performs: it runs no model turns,
/// and the person may confirm their own commands there
/// ([`KernelDb::is_person`]).
pub(crate) fn insert_new_context_rows(db: &KernelDb, row: &ContextRow, placement: CharacterPlacement) -> KernelDbResult<()> {
    let default_ws = db.get_or_create_default_workspace(row.created_by)?;
    let live_character = |performer: kaijutsu_types::PrincipalId| -> KernelDbResult<()> {
        if db.get_character(performer)?.filter(|sheet| sheet.retired_at.is_none()).is_none() {
            return Err(KernelDbError::Validation("performer must name a live character".into()));
        }
        Ok(())
    };
    let performer = match placement {
        CharacterPlacement::Start { performer, senpai } => {
            live_character(performer)?;
            if senpai.is_none() {
                return Err(KernelDbError::Validation(
                    "a new context answers to a senpai: only a root console has none, and `kj character create` makes it".into(),
                ));
            }
            Some(performer)
        }
        CharacterPlacement::Shadow { performer, .. } => {
            live_character(performer)?;
            Some(performer)
        }
        CharacterPlacement::Rotate { predecessor } => {
            let performer = db.require_context_character(predecessor)?.principal_id;
            live_character(performer)?;
            Some(performer)
        }
        CharacterPlacement::Senpai(_) => None,
    };
    db.insert_context_with_document(row, default_ws)?;
    match placement {
        CharacterPlacement::Senpai(senpai) => {
            db.check_senpai_edge(row.context_id, None, Some(senpai))?;
            db.set_context_senpai(row.context_id, Some(senpai))?;
        }
        CharacterPlacement::Start { performer, senpai } => {
            db.write_context_character(row.context_id, performer, senpai, None)?;
        }
        CharacterPlacement::Shadow { performer, senpai, model_role } => {
            db.write_context_character_modeled(row.context_id, performer, Some(senpai), None, Some(model_role))?;
        }
        CharacterPlacement::Rotate { predecessor } => {
            // The successor rides the predecessor's beat tracks, as a fork does.
            db.copy_attachments(predecessor, row.context_id)?;
            // Watches restart on the successor; the predecessor's stay with it.
            db.copy_watches(predecessor, row.context_id)?;
            let predecessor = db.require_context_character(predecessor)?;
            // Only a root console rotates into a context with no senpai.
            db.check_senpai_edge(row.context_id, Some(predecessor.principal_id), predecessor.senpai_ctx)?;
            db.write_context_character(row.context_id, predecessor.principal_id, predecessor.senpai_ctx, predecessor.persona.as_deref())?;
        }
    }
    if let Some(performer) = performer
        && !db.is_person(performer)?
    {
        let reviewer = db.route_review(crate::kernel_db::ReviewQuery::ask(row.context_id, performer))?.reviewer();
        if performer == reviewer {
            return Err(KernelDbError::Validation("the performer cannot review its own work".into()));
        }
    }
    Ok(())
}

/// The model of each listed context, read once for the whole listing from
/// the context slots and nothing else. A context whose binding cannot be
/// read is logged and listed with the error in its model column, so one
/// corrupt slot hides no other context.
fn context_bindings<'a>(
    db: &KernelDb,
    rows: impl Iterator<Item = &'a ContextRow>,
) -> std::collections::HashMap<ContextId, ContextBound> {
    let mut bound = std::collections::HashMap::new();
    for row in rows {
        let model = match crate::model_resolution::context_model(db, row.context_id) {
            Ok(crate::model_resolution::ContextModelLookup::Model(m)) => Some(format!("{}/{}", m.backend, m.model)),
            Ok(crate::model_resolution::ContextModelLookup::None(_)) => None,
            Err(e) => {
                tracing::error!("model binding of {} unreadable: {e}", row.context_id.short());
                Some(format!("(model unreadable: {e})"))
            }
        };
        bound.insert(row.context_id, ContextBound { model });
    }
    bound
}

impl KjDispatcher {
    /// Validate user-supplied config BEFORE any mutation: the `--env
    /// KEY=VALUE` shape and a `--cwd` the shell enters. No writes, so callers
    /// can bail out cleanly without leaving a half-configured (or orphan)
    /// context behind.
    async fn resolve_context_config(
        &self,
        cfg: &ContextConfig,
        caller: &KjCaller,
        cwd_check_context: ContextId,
    ) -> Result<(), String> {
        if let Some(env) = cfg.env_spec.iter().find(|e| !e.contains('=')) {
            return Err(format!("--env requires KEY=VALUE format, got '{env}'"));
        }

        if let Some(cwd) = &cfg.cwd_spec {
            self.check_cwd(caller, cwd_check_context, cwd).await.map_err(|e| format!("--cwd {e}"))?;
        }

        Ok(())
    }

    /// Check that `cwd` is a directory the shell's `cd` enters, through a
    /// shell built in `context` for `caller`. The error names the path.
    async fn check_cwd(&self, caller: &KjCaller, context: ContextId, cwd: &str) -> Result<(), String> {
        let identity = crate::runtime::context_shell::ShellIdentity {
            requester: caller.principal_id, performer: caller.actor_id, reviewer: caller.reviewer_id,
            context, session: caller.session_id,
        };
        crate::runtime::shell_state::check_shell_cwd(self, identity, std::path::Path::new(cwd)).await
    }

    /// Apply already-validated config to an existing context row and return
    /// the human-readable change list. Assumes [`Self::resolve_context_config`]
    /// has already run, so only DB I/O errors surface.
    async fn apply_context_config(
        &self,
        target_id: ContextId,
        cfg: &ContextConfig,
    ) -> Result<Vec<String>, String> {
        // One transaction: a failure on a later field (an `--env` key is
        // validated at write time) must not leave an earlier one committed.
        let changes = {
            let guard = self.kernel_db().lock();
            let applied = guard.in_transaction(|db| {
                let mut changes = Vec::new();

                if cfg.system_prompt.is_some() {
                    let current = db
                        .get_context(target_id)
                        ?
                        .ok_or_else(|| {
                            crate::kernel_db::KernelDbError::NotFound(format!(
                                "context {}",
                                target_id.short()
                            ))
                        })?;
                    let new_prompt = cfg
                        .system_prompt
                        .as_deref()
                        .or(current.system_prompt.as_deref());
                    db.update_settings(target_id, new_prompt)?;
                    changes.push("system-prompt".to_string());
                }

                if let Some(ref cwd) = cfg.cwd_spec {
                    let shell = ContextShellRow {
                        context_id: target_id,
                        cwd: Some(cwd.clone()),
                        updated_at: kaijutsu_types::now_millis() as i64,
                    };
                    db.upsert_context_shell(&shell)?;
                    changes.push(format!("cwd={cwd}"));
                }

                for env in &cfg.env_spec {
                    // KEY=VALUE shape validated upstream; every pair lands.
                    if let Some((key, value)) = env.split_once('=') {
                        db.set_context_env(target_id, key, value)?;
                        changes.push(format!("env {key}={value}"));
                    }
                }

                if let Some(egress) = &cfg.egress {
                    if db.context_authority(target_id, egress.caller_actor, crate::kernel_db::GovernedAct::Egress)?.is_err() {
                        return Err(crate::kernel_db::KernelDbError::Validation("egress assignment authority changed before commit".into()));
                    }
                    for host in &egress.allow {
                        db.add_context_egress(target_id, host)?;
                        changes.push(format!("egress-allow {host}"));
                    }
                    for host in &egress.deny {
                        db.remove_context_egress(target_id, host)?;
                        changes.push(format!("egress-deny {host}"));
                    }
                }

                if let Some(guardian_opt) = &cfg.guardian_spec {
                    match guardian_opt {
                        Some(name) => {
                            let guardian = db.get_character_by_name(name)?.ok_or_else(|| {
                                crate::kernel_db::KernelDbError::NotFound(format!(
                                    "guardian character '{name}'"
                                ))
                            })?;
                            db.set_context_guardian(target_id, Some(guardian.principal_id))?;
                            changes.push(format!("guardian={name}"));
                        }
                        None => {
                            db.set_context_guardian(target_id, None)?;
                            changes.push("guardian=(cleared)".to_string());
                        }
                    }
                }

                Ok(changes)
            });
            applied.map_err(|e| e.to_string())?
        };
        // db lock released here

        Ok(changes)
    }

    pub(crate) async fn dispatch_context(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return clap_help_for::<ContextArgs>();
        }
        let parsed = match super::try_parse_cached::<ContextArgs, _, _>(argv) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj context: {e}"));
            }
        };

        // Mutating an existing context requires Operator. `scratch` (bootstrap
        // entry point), read/navigation verbs, and `rebind` (re-runs rc lifecycle
        // to assign loadouts; gating it behind Operator would lock out the repair
        // it exists to provide) stay ungated. `conclude`/`promote`/`demote`
        // check per-target authority in `require_placement_authority`; bulk
        // `archive`/`rotate` take Operator or a live root character; single
        // `archive` checks the direct-senpai exception after target resolution.
        let changes_controls = matches!(&parsed.command, ContextCommand::Control(c) if c.changes_list());
        if (changes_controls || matches!(
            parsed.command,
            ContextCommand::Create { .. }
                | ContextCommand::Set { .. }
                | ContextCommand::Unset { .. }
                | ContextCommand::Rename { .. }
                | ContextCommand::Archive { children: true, .. }
                | ContextCommand::Rotate { .. }
                | ContextCommand::Retag { .. }
                | ContextCommand::Hydrate { .. }
        )) && let Err(denied) =
            self.require_cap(caller, crate::mcp::Capability::Operator, "context")
        {
            let senpai_seat = self.require_cap(caller, crate::mcp::Capability::Senpai, "context").is_ok();
            let senpai_allowed = matches!(
                parsed.command,
                ContextCommand::Create { .. } | ContextCommand::Rotate { .. }
            ) && senpai_seat;
            let human = matches!(parsed.command, ContextCommand::Archive { .. } | ContextCommand::Rotate { .. })
                && match self.caller_is_live_root(caller) {
                    Ok(human) => human,
                    Err(e) => return KjResult::Err(format!("kj context: {e}")),
                };
            if !senpai_allowed && !human {
                return denied;
            }
        }

        match parsed.command {
            ContextCommand::List { tree, senpai } => boxed(|| self.context_list(tree, senpai.as_deref(), caller)).await,
            ContextCommand::Info { context } => {
                boxed(|| self.context_info(context.as_deref(), caller)).await
            }
            ContextCommand::Turns { context, limit } => {
                self.context_turns(context.as_deref(), limit, caller)
            }
            ContextCommand::Prompt { context } => {
                boxed(|| self.context_prompt(context.as_deref(), caller)).await
            }
            ContextCommand::Current => boxed(|| self.context_current(caller)).await,
            ContextCommand::Switch { context } => boxed(|| self.context_switch(&context, caller)).await,
            ContextCommand::Scratch => boxed(|| self.context_scratch(caller)).await,
            ContextCommand::Rebind { context } => {
                boxed(|| self.context_rebind(context.as_deref(), caller)).await
            }
            ContextCommand::Set { context, senpai: Some(senpai), .. } => {
                boxed(|| self.context_set_senpai(context.as_deref(), &senpai, caller)).await
            }
            ContextCommand::Set { context, egress_allow, egress_deny, senpai: None, no_guardian, config } => {
                let mut cfg: ContextConfig = config.into();
                if no_guardian {
                    cfg.guardian_spec = Some(None);
                }
                boxed(|| self.context_set(context.as_deref(), &egress_allow, &egress_deny, cfg, caller)).await
            }
            ContextCommand::Unset { context, env } => {
                self.context_unset(context.as_deref(), env.as_deref(), caller)
            }
            ContextCommand::Log { context } => self.context_log(context.as_deref(), caller),
            ContextCommand::Archive { context, children: false, .. } => match context {
                Some(context) => boxed(|| self.context_archive(&context, caller)).await,
                None => KjResult::Err(
                    "kj context archive: name the context to archive, or pass --children".to_string(),
                ),
            },
            ContextCommand::Archive { context, children: true, performer } => {
                boxed(|| self.context_archive_children(context.as_deref(), performer.as_deref(), caller)).await
            }
            ContextCommand::Create { character, name, parent, senpai, cwd_optional, config } => {
                boxed(|| self.context_create(
                    name.as_deref(),
                    parent.as_deref(),
                    senpai.as_deref(),
                    &character,
                    cwd_optional,
                    *config,
                    caller,
                ))
                .await
            }
            ContextCommand::Rotate { context, migrate, drop, compact, keep, handoff } => {
                let compact = compact.then(|| keep.map_or(DEFAULT_ROTATE_KEEP, |keep| keep as usize));
                // Boxed, as create and archive are: the rotation carries the
                // successor's create lifecycle and its own archive lifecycle,
                // and every `kj context` dispatch future would hold them.
                boxed(|| self.context_rotate(
                    context.as_deref(),
                    migrate.then_some(drop.as_slice()),
                    compact,
                    handoff.as_deref(),
                    caller,
                ))
                .await
            }
            ContextCommand::Conclude { context } => boxed(|| self.context_conclude(&context, caller)).await,
            ContextCommand::Promote { context } => boxed(|| self.context_promote(&context, caller)).await,
            ContextCommand::Demote { context } => boxed(|| self.context_demote(&context, caller)).await,
            ContextCommand::Pause { context } => boxed(|| self.context_pause(&context, caller, true)).await,
            ContextCommand::Resume { context } => boxed(|| self.context_pause(&context, caller, false)).await,
            ContextCommand::Rename { name, context } => {
                boxed(|| self.context_rename(&name, context.as_deref(), caller)).await
            }
            ContextCommand::Retag { label, context } => {
                boxed(|| self.context_retag(&label, &context, caller)).await
            }
            ContextCommand::Hydrate {
                context,
                window,
                mark,
                clear,
            } => self.context_hydrate(context.as_deref(), window, mark.as_deref(), clear, caller),
            ContextCommand::Control(command) => self.context_control(command, caller),
        }
    }

    async fn context_list(&self, tree: bool, senpai: Option<&str>, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        if let Some(senpai) = senpai {
            let listed = (|| -> Result<Vec<ContextRow>, String> {
                let senpai = resolve_senpai_arg(senpai, caller, &db, true)?;
                db.list_kohai(senpai).map_err(|e| e.to_string())
            })();
            match listed {
                Ok(contexts) => {
                    let bound = context_bindings(&db, contexts.iter());
                    let text = format_context_table(&contexts, caller.context_id, &bound);
                    let ids = context_handles(contexts.iter());
                    KjResult::ok_with_data(text, ids)
                }
                Err(e) => KjResult::Err(format!("kj context list: {e}")),
            }
        } else if tree {
            match db.context_dag() {
                Ok(dag) => {
                    let bound = context_bindings(&db, dag.iter().map(|(row, _)| row));
                    let text = format_context_tree(&dag, caller.context_id, &bound);
                    let ids = context_handles(dag.iter().map(|(row, _)| row));
                    KjResult::ok_with_data(text, ids)
                }
                Err(e) => KjResult::Err(format!("kj context list: {e}")),
            }
        } else {
            match db.list_active_contexts() {
                Ok(contexts) => {
                    let bound = context_bindings(&db, contexts.iter());
                    let text = format_context_table(&contexts, caller.context_id, &bound);
                    let ids = context_handles(contexts.iter());
                    KjResult::ok_with_data(text, ids)
                }
                Err(e) => KjResult::Err(format!("kj context list: {e}")),
            }
        }
    }

    async fn context_info(&self, context: Option<&str>, caller: &KjCaller) -> KjResult {
        // The row and the facts that need `await` come first; the sections
        // then run synchronously under one database lock, which must not be
        // held across an await (`parking_lot::MutexGuard` is `!Send` here).
        let row = {
            let db = self.kernel_db().lock();
            let target_id = match super::refs::resolve_context_arg(context, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context info: {e}")),
            };
            match db.get_context(target_id) {
                Ok(Some(r)) => r,
                Ok(None) => return KjResult::Err("kj context info: not found".to_string()),
                Err(e) => return KjResult::Err(format!("kj context info: {e}")),
            }
        };
        let cost = match self.context_cost(row.context_id).await {
            Ok(cost) => cost,
            Err(e) => return KjResult::Err(format!("kj context info: {e}")),
        };
        // A context with no performer still routes its asks: the gate climbs
        // the senpai chain with the system as the actor.
        let review = match row.performer {
            Some(_) => self.kernel().resolve_context_review(row.context_id).await,
            None => self.kernel().resolve_context_review_for(row.context_id, PrincipalId::system()).await,
        };
        let gate = super::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await;
        // The long-running OTel trace id lives on the in-memory drift handle,
        // not the persisted row.
        let trace_id = self.drift_router().read().trace_id_for_context(row.context_id);

        let (version, handoff_note_at) =
            super::context_info::read_block_facts(self.kernel_db(), self.block_store(), &row);
        let db = self.kernel_db().lock();
        let view = super::context_info::InfoView {
            db: &db,
            kernel: self.kernel(),
            version,
            handoff_note_at,
            row: &row,
            caller,
            trace_id,
            review: &review,
            cost: cost.as_ref(),
            gate: &gate,
        };
        match super::context_info::build(&view, super::context_info::REGISTRY) {
            Ok((text, record)) => KjResult::ok_with_data(text, record),
            Err(e) => KjResult::Err(format!("kj context info: {e}")),
        }
    }

    /// `kj context turns`: a context's recorded model turns, newest first.
    fn context_turns(&self, context: Option<&str>, limit: usize, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let target_id = match super::refs::resolve_context_arg(context, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj context turns: {e}")),
        };
        let turns = match db.list_turns(target_id, limit) {
            Ok(turns) => turns,
            Err(e) => return KjResult::Err(format!("kj context turns: {e}")),
        };
        let names = |principal: kaijutsu_types::PrincipalId| {
            db.get_character(principal).ok().flatten().map(|c| c.name).unwrap_or_else(|| principal.short())
        };
        let mut text = String::new();
        let mut records = Vec::new();
        for turn in &turns {
            let start = &turn.start;
            let performer = names(start.performer);
            let ended = turn.stop_reason.as_deref().unwrap_or("running");
            let tool_uses = match db.turn_tool_uses(start.turn_id) {
                Ok(uses) => uses,
                Err(e) => return KjResult::Err(format!("kj context turns: tool uses: {e}")),
            };
            let tools = if tool_uses.is_empty() { String::new() } else { format!(", tools {}", describe_tool_uses(&tool_uses)) };
            text.push_str(&format!(
                "{} {} {performer} {}/{} (role {}) {ended}: {} calls, {} in, {} out, cache read {}, write {}, reasoning {}{tools}\n",
                start.turn_id.short(),
                start.started_at,
                start.provider,
                start.model,
                start.role,
                turn.llm_calls,
                turn.input_tokens,
                turn.output_tokens,
                turn.cache_read_tokens,
                turn.cache_write_tokens,
                turn.reasoning_tokens,
            ));
            records.push(serde_json::json!({
                "tool_uses": tool_uses_json(&tool_uses),
                "turn_id": start.turn_id.to_hex(),
                "context_id": start.context_id.to_hex(),
                "performer": start.performer.to_hex(),
                "performer_name": performer,
                "role": start.role,
                "provider": start.provider,
                "model": start.model,
                "started_at": start.started_at,
                "ended_at": turn.ended_at,
                "stop_reason": turn.stop_reason,
                "llm_calls": turn.llm_calls,
                "input_tokens": turn.input_tokens,
                "output_tokens": turn.output_tokens,
                "cache_read_tokens": turn.cache_read_tokens,
                "cache_write_tokens": turn.cache_write_tokens,
                "reasoning_tokens": turn.reasoning_tokens,
            }));
        }
        if turns.is_empty() {
            text.push_str("no turns recorded\n");
        }
        KjResult::ok_with_data(text.trim_end().to_string(), serde_json::Value::Array(records))
    }

    /// Render the system prompt this context would receive, reusing the
    /// turn-path builder (`build_system_prompt`, `extract_system_prompt_sections`,
    /// `context_model`). Omits `<model>` addendum fields if the model backend is
    /// unresolved; refuses `Staging` contexts just like `spawn_llm_for_prompt`.
    async fn context_prompt(&self, context: Option<&str>, caller: &KjCaller) -> KjResult {
        // Same !Send guard-scoping constraint as context_info: KernelDb's
        // parking_lot::MutexGuard must not cross an `.await` below.
        let (target_id, row, bound_model, performer, _) = {
            let db = self.kernel_db().lock();

            // Resolve target context (default: current)
            let target_id = match super::refs::resolve_context_arg(context, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context prompt: {e}")),
            };

            let row = match db.get_context(target_id) {
                Ok(Some(r)) => r,
                Ok(None) => return KjResult::Err("kj context prompt: not found".to_string()),
                Err(e) => return KjResult::Err(format!("kj context prompt: {e}")),
            };

            let bound_model = match crate::model_resolution::context_model(&db, target_id) {
                Ok(found) => found,
                Err(e) => return KjResult::Err(format!("kj context prompt: model binding: {e}")),
            };

            let character = |principal_id: PrincipalId| -> Result<crate::llm::CharacterIdentity, KjResult> {
                let sheet = db.get_character(principal_id)
                    .map_err(|e| KjResult::Err(format!("kj context prompt: character lookup: {e}")))?
                    .ok_or_else(|| KjResult::Err(format!("kj context prompt: assigned character {principal_id} has no sheet")))?;
                if sheet.retired_at.is_some() {
                    return Err(KjResult::Err(format!("kj context prompt: assigned character {} is retired", sheet.name)));
                }
                Ok(crate::llm::CharacterIdentity { principal_id, name: sheet.name })
            };
            let performer = match row.performer.map(character).transpose() {
                Ok(value) => value,
                Err(error) => return error,
            };
            (target_id, row, bound_model, performer, ())
        };
        // The senpai this context answers to, the same fact the turn path
        // reads (llm_stream.rs).
        let senpai = match crate::llm::system_prompt::senpai_fact(&self.kernel_db().lock(), target_id) {
            Ok(fact) => fact,
            Err(error) => return KjResult::Err(format!("kj context prompt: performer: {error}")),
        };

        // Situational label and state come from the live DriftRouter
        // handle, NOT the KernelDb row — mirroring exactly what
        // `spawn_llm_for_prompt` reads for a real turn (llm_stream.rs). A
        // resolved target_id with no drift handle renders both absent, same
        // as the turn path would.
        let (ctx_label, ctx_state) = {
            let drift = self.drift_router().read();
            match drift.get(target_id) {
                Some(h) => (h.label.clone(), Some(h.state)),
                None => (None, None),
            }
        };

        // Mirror the turn path's staging guard (llm_stream.rs's
        // `spawn_llm_for_prompt`) exactly: a staged context refuses a turn,
        // so this preview refuses too rather than rendering a prompt that
        // could not actually run.
        if ctx_state == Some(ContextState::Staging) {
            return KjResult::Err(
                "kj context prompt: context is in staging mode — commit to enable LLM prompts"
                    .to_string(),
            );
        }

        // The context's `model` slot. Unlike the turn
        // path, a context with no model does not error here: previewing a
        // prompt is what you do before giving the character a model.
        let (resolved_backend, resolved_model) = match &bound_model {
            crate::model_resolution::ContextModelLookup::Model(m) => (Some(m.backend.clone()), Some(m.model.clone())),
            crate::model_resolution::ContextModelLookup::None(_) => (None, None),
        };

        // rc sections: the (Role::System, BlockKind::Text) blocks the rc
        // create/fork lifecycle dropped into this context's block store —
        // the SAME extractor the turn path calls, so this can't drift from
        // what's really sent.
        let rc_sections = match crate::llm::read_system_prompt_sections(self.block_store(), target_id) {
            Ok(sections) => sections,
            Err(e) => return KjResult::Err(format!(
                "kj context prompt: could not read this context's instruction blocks: {e}"
            )),
        };

        let situational = crate::llm::SituationalContext {
            context_id: Some(target_id),
            context_label: ctx_label.clone(),
            context_state: ctx_state,
            provider: resolved_backend.clone(),
            model: resolved_model.clone(),
            performer,
            senpai,
        };
        let prompt = crate::llm::build_system_prompt(&situational, &rc_sections);

        // The <situation> tail, sliced out of the already-assembled prompt
        // rather than re-derived from `situational` — guarantees
        // `data.situation` can never disagree with what actually landed in
        // `data.prompt` (empty when situational was empty and no
        // <situation> block was emitted).
        let situation = prompt
            .find("<situation>")
            .map(|idx| prompt[idx..].to_string())
            .unwrap_or_default();

        let label_display = ctx_label
            .or(row.label.clone())
            .unwrap_or_else(|| target_id.short());
        let char_count = prompt.chars().count();
        let message =
            format!("Context: {label_display} ({})\nChars:   {char_count}\n\n{prompt}", target_id.short());

        // Structured record: the assembled string plus the individual
        // layers, so a caller can diff which selected section changed (or just
        // the live tool list) without re-running the
        // assembly itself.
        let record = serde_json::json!({
            "context_id": target_id.to_hex(),
            "label": label_display,
            "char_count": char_count,
            "resolved_backend": resolved_backend,
            "resolved_model": resolved_model,
            "prompt": prompt,
            "rc_sections": rc_sections,
            "situation": situation,
        });

        KjResult::ok_with_data(message, record)
    }

    async fn context_current(&self, caller: &KjCaller) -> KjResult {
        let Some(ctx_id) = caller.context_id else {
            return KjResult::ok("No active context joined. Use 'kj context switch' to join one.");
        };

        let router = self.drift_router().read();
        let label = router
            .get(ctx_id)
            .and_then(|h| h.label.clone())
            .unwrap_or_else(|| "(unlabeled)".into());

        KjResult::ok(format!(
            "Current context: {} [{}]",
            label,
            ctx_id.to_hex()
        ))
    }

    async fn context_switch(&self, query: &str, caller: &KjCaller) -> KjResult {
        let ctx_ref = parse_context_ref(query);

        // Resolve using DriftRouter for live state (not just DB)
        let resolved = {
            let db = self.kernel_db().lock();
            resolve_context_ref(&ctx_ref, caller, &db)
        };

        match resolved {
            Ok(target_id) => {
                if Some(target_id) == caller.context_id {
                    return KjResult::ok("already in that context".to_string());
                }
                // Get label for display
                let label = {
                    let router = self.drift_router().read();
                    router
                        .get(target_id)
                        .and_then(|h| h.label.clone())
                        .unwrap_or_else(|| target_id.short())
                };
                KjResult::Switch(target_id, format!("switched to {}", label))
            }
            Err(e) => KjResult::Err(format!("kj context switch: {e}")),
        }
    }

    /// `kj context create`: makes a new context performed by `character`,
    /// answering to the caller's context (or `--senpai` if authorized).
    /// `--parent` is provenance only and defaults to the caller's context.
    pub(crate) async fn context_create(
        &self,
        label: Option<&str>,
        parent: Option<&str>,
        senpai: Option<&str>,
        character: &str,
        cwd_optional: bool,
        config: ContextConfigArgs,
        caller: &KjCaller,
    ) -> KjResult {
        let mut cfg: ContextConfig = config.into();
        let label_named = label.is_some();

        // A new context answers to its creator's context, so only a live
        // character may create one.
        match self.kernel_db().lock().get_character(caller.actor_id) {
            Ok(Some(sheet)) if sheet.retired_at.is_none() => {}
            Ok(Some(sheet)) => return KjResult::Err(format!(
                "kj context create: {} is retired and cannot create a context", sheet.name
            )),
            Ok(None) => return KjResult::Err(
                "kj context create: the caller has no character sheet; a new context answers to its creator, \
                 so only a live character may create one"
                    .to_string(),
            ),
            Err(e) => return KjResult::Err(format!("kj context create: {e}")),
        }

        // The performer, its label and the rc directory it runs are fixed
        // before any mutation: `--name`, else the character's name (suffixed
        // while a live context holds it), and the character's `rc_dir`.
        let (performer, label, rc_dir) = {
            let db = self.kernel_db().lock();
            let sheet = match db.get_character_by_name(character) {
                Ok(Some(row)) if row.retired_at.is_some() => return KjResult::Err(format!(
                    "kj context create: character '{character}' is retired; choose a live character with `kj character list`"
                )),
                Ok(Some(row)) => row,
                Ok(None) => return KjResult::Err(format!(
                    "kj context create: no character named '{character}'; use `kj character list` or `kj character create <name>`"
                )),
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            };
            // A default label is chosen now for the checks below and chosen
            // again under the insert's lock, so two creates never race for it.
            let label = match label {
                Some(label) => label.to_string(),
                None => match first_free_label(&db, &sheet.name) {
                    Ok(label) => label,
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                },
            };
            let rc_dir = match crate::rc::performer_rc_dir(&sheet) {
                Ok(dir) => dir,
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            };
            (sheet.principal_id, label, rc_dir)
        };
        // A seat without `operator` supervises kohai: a banto's create rc
        // binds `operator`. A live root character and the rc lifecycle are
        // not narrowed. Every create path comes through here.
        if self.require_cap(caller, crate::mcp::Capability::Operator, "context").is_err() {
            match self.caller_is_live_root(caller) {
                Ok(true) => {}
                Ok(false) if rc_dir == "kohai" => {}
                Ok(false) => return KjResult::Err(format!(
                    "kj context create: a seat without `operator` creates only kohai (a character whose rc \
                     directory is `kohai`); '{character}' runs `{rc_dir}`"
                )),
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            }
        }
        let default_label_of = (!label_named).then(|| character.to_string());
        let mut label = label;

        // `--parent` names the provenance explicitly, or it defaults to the
        // caller's current context. A caller with no current context and no
        // `--parent` refuses rather than minting a stray root context —
        // create never mints a parentless row; boot's `ensure_root_contexts`,
        // `kj context scratch`, and a few other internal paths do.
        let parent_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(parent, caller, &db) {
                Ok(id) => Some(id),
                Err(_) if parent.is_none() => {
                    return KjResult::Err(
                        "kj context create: no current context and no --parent given; \
                         name one with --parent <context>"
                            .to_string(),
                    );
                }
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            }
        };

        // The senpai: the context `--senpai` names, which the caller's
        // character must be the character of or the lineage root of, or else
        // the caller's own context. A caller with no context has nothing to
        // answer to, and the kernel does not guess one.
        let senpai_ctx = {
            let db = self.kernel_db().lock();
            let (context, via_flag) = match senpai {
                Some(senpai) => match resolve_senpai_arg(senpai, caller, &db, false) {
                    Ok(id) => (id, true),
                    Err(e) => return KjResult::Err(format!("kj context create: --senpai: {e}")),
                },
                None => match caller.context_id {
                    Some(id) => (id, false),
                    None => return KjResult::Err(
                        "kj context create: the new context's senpai is the context it is created from, \
                         and the caller has no current context; run this from the context that should \
                         supervise it, or name one with --senpai"
                            .to_string(),
                    ),
                },
            };
            // By default, anyone may start a kohai in a root's own console
            // (the gate's ask to the root is the control there), and a
            // context's own rc lifecycle may start one under itself, as it
            // may archive its own kohai. Every other context, and any
            // explicit --senpai, follows the placing rule.
            let in_rc_lifecycle = caller.privileged && caller.rc_depth > 0;
            let exempt = !via_flag && (in_rc_lifecycle || match db.is_root_console(context) {
                Ok(root_console) => root_console,
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            });
            if !exempt {
                match db.may_place_under(context, caller.actor_id) {
                    Ok(Ok(_)) => {}
                    Ok(Err(refusal)) => return KjResult::Err(format!("kj context create: {refusal}")),
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                }
            }
            context
        };

        // The rc lifecycle runs the performer's directory,
        // /config/rc/<rc_dir>/<verb>/. The rest of the config is applied
        // after the context exists.

        // Refuse a performer whose rc directory's `create` bucket is missing
        // or holds no candidate script, also before any mutation.
        // `load_scripts` reads an absent directory as zero scripts, not a
        // failure — legitimate for verbs a directory has no work at, but
        // `create` is the lifecycle that binds a context's loadout. Left
        // unchecked, this would commit a context whose create lifecycle runs
        // nothing: an inert row (deny-by-default, no loadout) with no error
        // to explain it.
        match crate::rc::create_bucket_has_candidates(self, &rc_dir).await {
            Ok(true) => {}
            Ok(false) => {
                return KjResult::Err(format!(
                    "kj context create: {character}'s rc directory '{rc_dir}' has no create \
                     scripts at {}; the context would be committed inert \
                     (deny-by-default, no loadout) with no create lifecycle to bind one. \
                     Add a script there, point the character at another directory with \
                     `kj character set {character} --rc <dir>`, or run `kaijutsu-server rc \
                     reseed` to restore the shipped bucket.",
                    kaijutsu_types::paths::rc_dir(&rc_dir, crate::rc::VERB_CREATE),
                ));
            }
            Err(e) => {
                return KjResult::Err(format!(
                    "kj context create: could not check the '{rc_dir}' create bucket \
                     for scripts: {e}"
                ));
            }
        }

        // The beat is no longer a Rust special-case here: arming a musician is an
        // rc step (`musician/create/S20-arm.kai` runs `kj transport arm`), so a
        // context is a beat participant exactly when its directory's `create/`
        // rc arms it, and a new beat-bearing role needs no kernel edit.

        // `--cwd-optional` drops a `--cwd` the kernel cannot use, and the
        // create continues as if it had not been given.
        let mut cwd_refused = None;
        if cwd_optional
            && let Some(cwd) = cfg.cwd_spec.clone()
            && let Some(check_in) = parent_id.or(caller.context_id)
            && let Err(e) = self.check_cwd(caller, check_in, &cwd).await
        {
            cwd_refused = Some(format!("--cwd {e}"));
            cfg.cwd_spec = None;
        }

        // Without `--cwd`, the new context starts in the caller's cwd, as
        // `kj fork` does. A cwd that no longer resolves refuses the create.
        if cfg.cwd_spec.is_none()
            && let Some(current) = caller.context_id
        {
            let inherited = match crate::runtime::shell_state::read_context_cwd(&self.kernel_db().lock(), current) {
                Ok(cwd) => cwd,
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            };
            if let Some(cwd) = inherited {
                let cwd = cwd.to_string_lossy().into_owned();
                if let Err(e) = self.check_cwd(caller, current, &cwd).await {
                    return KjResult::Err(format!(
                        "kj context create: the current context's cwd {e}; name the new \
                         context's directory with --cwd DIR"
                    ));
                }
                cfg.cwd_spec = Some(cwd);
            }
        }

        // Validate the rest before any mutation so a typo'd --env or --cwd
        // can't leave an orphan context behind.
        let Some(cwd_check_context) = parent_id.or(caller.context_id) else {
            return KjResult::Err("kj context create: no parent context".into());
        };
        if let Err(e) = self.resolve_context_config(&cfg, caller, cwd_check_context).await {
            return KjResult::Err(format!("kj context create: {e}"));
        }
        let new_id = ContextId::new();

        // Resolve the performer before validating its model assignment. The
        // final insertion repeats the liveness and reviewer checks under its
        // transaction because either can change while that async validation runs.
        // The requester remains the context creator; rc output belongs to the
        // invoking performer.
        let admission = {
            // The context does not exist yet, so routing starts at the senpai
            // it will name. A context a person performs runs no model turn,
            // so it has no model performer to review.
            let person = match self.kernel_db().lock().is_person(performer) {
                Ok(person) => person,
                Err(error) => return KjResult::Err(format!("kj context create: {error}")),
            };
            if !person
                && let Err(error) = self.kernel().validate_model_review_assignment(crate::kernel_db::ReviewFrom::Senpai(senpai_ctx), performer).await
            {
                return KjResult::Err(format!("kj context create: {error}"));
            }
            let row = ContextRow {
                context_id: new_id,
                label: Some(label.clone()),
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.principal_id,
                forked_from: parent_id,
                fork_kind: None,
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
            };
            let db = self.kernel_db().lock();
            let mut row = row;
            if let Some(name) = &default_label_of {
                match first_free_label(&db, name) {
                    Ok(free) => {
                        label = free;
                        row.label = Some(label.clone());
                    }
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                }
            }
            if let Err(e) = insert_new_context_checked(&db, &row, CharacterPlacement::Start { performer, senpai: Some(senpai_ctx) }) {
                return KjResult::Err(format!("kj context create: {e}"));
            }
            crate::runtime::admission::ContextAdmission::for_inserted(&row)
        };

        // Register in DriftRouter
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(new_id, Some(&label), parent_id, caller.principal_id) {
                return KjResult::Err(format!("kj context create: {e}"));
            }
        }

        // Apply settable config (system-prompt, cwd, env) now that the row
        // and drift handle exist. Validated above; only DB I/O errors surface
        // here.
        let config_changes = match self.apply_context_config(new_id, &cfg).await {
            Ok(changes) => changes,
            Err(e) => return KjResult::Err(format!("kj context create: {e}")),
        };

        // Run rc create-lifecycle scripts after committing the context. Script
        // failures retain their Error blocks. Lifecycle bookkeeping faults
        // report the committed state; retained settlement retries without
        // running source. Rebind only repairs a missing loadout.
        let lifecycle = crate::rc::run(
            self,
            crate::rc::RcInvocation {
                parent: parent_id,
                ..crate::rc::RcInvocation::new("create", &admission, &caller.cancel)
            },
            caller,
        )
            .await;

        if caller.cancel.is_cancelled() {
            return KjResult::Err(format!(
                "kj context create: context '{}' ({}) was committed, but its rc \
                 create lifecycle was cancelled",
                label,
                new_id.short()
            ));
        }
        if let Err(e) = lifecycle {
            return KjResult::Err(format!(
                "kj context create: context '{}' ({}) was committed, but its rc create lifecycle could not settle: {e}",
                label, new_id.short()
            ));
        }

        let mut msg = format!("created context '{}' ({})", label, new_id.short());
        if !config_changes.is_empty() {
            msg.push_str(&format!(" [{}]", config_changes.join(", ")));
        }
        if let Some(line) = cfg.cwd_spec.as_deref().and_then(|cwd| crate::runtime::shell_state::root_cwd_line(new_id, cwd)) {
            msg.push('\n');
            msg.push_str(&line);
        }
        // Say so when the new context has no model.
        let no_model = match crate::model_resolution::context_model(&self.kernel_db().lock(), new_id) {
            Ok(crate::model_resolution::ContextModelLookup::None(none)) => none.notice(),
            Ok(_) => None,
            Err(e) => Some(format!("could not read the context slots: {e}")),
        };
        if let Some(line) = &no_model {
            msg.push('\n');
            msg.push_str(line);
        }
        if let Some(refused) = &cwd_refused {
            msg.push_str(&format!("\n{refused}; created without it"));
        }
        // Report whether the retained context received a usable loadout.
        match self.has_usable_loadout(new_id) {
            Ok(true) => {}
            Ok(false) => msg.push_str(
                " — WARNING: its rc create lifecycle left it with no loadout, so it \
                 is inert (deny-by-default) and cannot widen itself. \
                 Read its Error blocks for why, then `kj context rebind` to repair.",
            ),
            Err(e) => msg.push_str(&format!(
                " — WARNING: could not read back its loadout to confirm the rc create \
                 lifecycle bound it: {e}"
            )),
        }
        // Bound is not loaded: with tools bound and none loaded, every turn refuses.
        match self.bound_with_nothing_loaded(new_id, caller.principal_id).await {
            Ok(Some(n)) => msg.push_str(&format!(
                " — WARNING: bound to {n} tools with none loaded, so every turn will \
                 refuse. Its rc create lifecycle needs a `kj tool load` line that worked; \
                 load some with `kj tool load -c '{id}' '<name>'`, and fix the rc's \
                 `kj tool load` lines before rotating (rotate refuses this state).",
                id = new_id.short()
            )),
            Ok(None) => {}
            Err(e) => msg.push_str(&format!(
                " — WARNING: could not read back which tools it has loaded: {e}"
            )),
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": new_id.to_hex(),
            "no_model": no_model,
            "cwd_refused": cwd_refused,
        }))
    }

    /// `kj context rebind [<ctx>]` — re-run `create` rc lifecycle on a context
    /// with no usable loadout (refuses archived contexts or contexts that
    /// already have a loadout; see `dispatch_context` for why this is ungated).
    async fn context_rebind(&self, target_arg: Option<&str>, caller: &KjCaller) -> KjResult {
        let (row, admission) = {
            let db = self.kernel_db().lock();
            let target_id = match super::refs::resolve_context_arg(target_arg, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context rebind: {e}")),
            };
            let row = match db.get_context(target_id) {
                Ok(Some(row)) => row,
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj context rebind: context {} not found",
                        target_id.short()
                    ));
                }
                Err(e) => return KjResult::Err(format!("kj context rebind: {e}")),
            };
            let admission = match crate::runtime::admission::ContextAdmission::acquire(&db, target_id) {
                Ok(admission) => admission,
                Err(e) => return KjResult::Err(format!("kj context rebind: {e}")),
            };
            (row, admission)
        };
        let target_id = row.context_id;

        if row.is_archived() {
            return KjResult::Err(format!(
                "kj context rebind: context {} is archived — archived contexts are \
                 retained work, inert by design; unarchive it first if it really \
                 needs a loadout",
                target_id.short()
            ));
        }

        match self.has_usable_loadout(target_id) {
            Ok(false) => {}
            Ok(true) => {
                return KjResult::Err(format!(
                    "kj context rebind: context {} already has a loadout — nothing to \
                     repair. Rebind is not a way to re-run `create` scripts on a warm \
                     context; they append stances and arm beats, and are not idempotent.",
                    target_id.short()
                ));
            }
            Err(e) => {
                return KjResult::Err(format!(
                    "kj context rebind: could not read context {}'s loadout, so there is \
                     no way to tell a repair from a re-run — refusing rather than \
                     guessing: {e}",
                    target_id.short()
                ));
            }
        }

        match self.rebind_loadout(target_id, row.forked_from, &admission, caller).await {
            Ok(true) => match self.bound_with_nothing_loaded(target_id, caller.principal_id).await {
                Ok(None) => KjResult::ok(format!(
                    "rebound context {} — the rc create lifecycle assigned it a loadout",
                    target_id.short()
                )),
                Ok(Some(n)) => KjResult::Err(format!(
                    "kj context rebind: context {id} is bound to {n} tools with none loaded, so every \
                     turn would still refuse. Fix the `kj tool load` lines in its rc create lifecycle, \
                     or load some with `kj tool load -c '{id}' '<name>'`.",
                    id = target_id.short()
                )),
                Err(e) => KjResult::Err(format!(
                    "kj context rebind: the loadout is bound, but reading which tools are loaded failed, \
                     so the repair is unconfirmed: {e}"
                )),
            },
            Ok(false) => KjResult::Err(format!(
                "kj context rebind: the rc create lifecycle ran but context {} still has \
                 no loadout — its binding step is still failing. Read the context's \
                 Error blocks for the reason.",
                target_id.short()
            )),
            Err(e) => KjResult::Err(format!("kj context rebind: {e}")),
        }
    }

    /// Re-run the rc `create` lifecycle against a context with no usable
    /// loadout and read back whether it now has one (used by `kj context rebind`
    /// and boot's `ensure_root_contexts`). Individual script failures land as
    /// Error blocks, so read-back is authoritative (`Ok(false)` means the
    /// lifecycle completed without binding a loadout).
    pub(crate) async fn rebind_loadout(
        &self,
        context_id: ContextId,
        forked_from: Option<ContextId>,
        admission: &crate::runtime::admission::ContextAdmission,
        caller: &KjCaller,
    ) -> Result<bool, String> {
        crate::rc::run(
            self,
            crate::rc::RcInvocation {
                parent: forked_from,
                ..crate::rc::RcInvocation::new("create", admission, &caller.cancel)
            },
            caller,
        )
        .await
        .map_err(|e| format!("rc create lifecycle: {e}"))?;

        self.has_usable_loadout(context_id).map_err(|e| {
            format!(
                "lifecycle ran, but reading context {}'s loadout back failed, so the \
                 repair is unconfirmed: {e}",
                context_id.short()
            )
        })
    }

    /// `kj context scratch` — get-or-create the well-known "scratch"
    /// context (the DM-yourself pattern, M5-F7). Idempotent: returns
    /// the existing context if labeled "scratch" already exists.
    async fn context_scratch(&self, caller: &KjCaller) -> KjResult {
        const SCRATCH_LABEL: &str = "scratch";

        // Resolve the label first; if found, return its id.
        {
            let db = self.kernel_db().lock();
            if let Ok(id) = db.resolve_context(SCRATCH_LABEL) {
                return KjResult::ok(format!(
                    "scratch context exists: {} ({})",
                    SCRATCH_LABEL,
                    id.short()
                ));
            }
        }

        // Otherwise create it.
        let new_id = ContextId::new();
        {
            let db = self.kernel_db().lock();
            let default_ws = match db.get_or_create_default_workspace(caller.principal_id) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context scratch: {e}")),
            };
            // Scratch answers to the root console above the context that
            // asked for it, else the only live root's.
            let senpai = match db.default_console_for(caller.context_id) {
                Ok(console) => console,
                Err(e) => return KjResult::Err(format!("kj context scratch: {e}")),
            };
            let row = ContextRow {
                context_id: new_id,
                label: Some(SCRATCH_LABEL.to_string()),
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.principal_id,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: Some(senpai), persona: None, board_id: None,
            };
            if let Err(e) = db.insert_placed_context(&row, default_ws) {
                return KjResult::Err(format!("kj context scratch: {e}"));
            }
        }
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(new_id, Some(SCRATCH_LABEL), None, caller.principal_id) {
                return KjResult::Err(format!("kj context scratch: {e}"));
            }
        }
        KjResult::ok(format!(
            "created scratch context: {} ({})",
            SCRATCH_LABEL,
            new_id.short()
        ))
    }

    /// Check `act` authority on `target`, returning a refusal message if denied.
    pub(crate) fn require_authority(
        &self,
        target: ContextId,
        caller: &KjCaller,
        act: crate::kernel_db::GovernedAct,
    ) -> Result<crate::kernel_db::Authority, String> {
        match self.kernel_db().lock().context_authority(target, caller.actor_id, act) {
            Ok(rule) => rule,
            Err(e) => Err(format!("could not check authority to {}: {e}", act.as_str())),
        }
    }

    /// The authority rule for a verb nested in an rc lifecycle, with the
    /// context whose lifecycle runs as the actor: passes only when the
    /// target's senpai is that context (its kohai, such as a judge shadow).
    /// A lifecycle has no more power than its context, so the context's
    /// character lends it nothing. A lifecycle with no context refuses.
    pub(crate) fn require_lifecycle_authority(
        &self,
        target: ContextId,
        caller: &KjCaller,
        act: crate::kernel_db::GovernedAct,
    ) -> Result<(), String> {
        let db = self.kernel_db().lock();
        let checked = (|| -> crate::kernel_db::KernelDbResult<Result<(), String>> {
            let Some(seat) = caller.context_id else {
                return Ok(Err(format!("an rc lifecycle with no context may not {}", act.as_str())));
            };
            // A context's performer may rotate it, and its lifecycle acts as
            // the context: the beat's `rotate` rc rotates its own seat.
            if target == seat && act == crate::kernel_db::GovernedAct::Rotate {
                return Ok(Ok(()));
            }
            let row = db.get_context(target)?.ok_or_else(|| crate::kernel_db::KernelDbError::NotFound(format!(
                "context {} has no row to check authority over", target.short()
            )))?;
            if row.senpai_ctx == Some(seat) {
                return Ok(Ok(()));
            }
            let seat_label = db.get_context(seat)?.and_then(|r| r.label).unwrap_or_else(|| seat.short());
            let target_label = row.label.unwrap_or_else(|| target.short());
            Ok(Err(format!(
                "{seat_label}'s rc lifecycle may {} only its own kohai, and {target_label} is not one",
                act.as_str()
            )))
        })();
        match checked {
            Ok(rule) => rule,
            Err(e) => Err(format!("could not check authority to {}: {e}", act.as_str())),
        }
    }

    /// `kj context set <ctx> [--system-prompt text] [--cwd path] [--env KEY=VALUE]`
    async fn context_set(
        &self,
        target_arg: Option<&str>,
        egress_allow: &[String],
        egress_deny: &[String],
        mut cfg: ContextConfig,
        caller: &KjCaller,
    ) -> KjResult {
        // Resolve target (brief lock; resolver borrows the db).
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(target_arg, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context set: {e}")),
            }
        };

        // Validate the env and cwd before touching the DB.
        if let Err(e) = self.resolve_context_config(&cfg, caller, target_id).await {
            return KjResult::Err(format!("kj context set: {e}"));
        }

        // `--egress-allow`/`--egress-deny` require authority over the target.
        if !egress_allow.is_empty() || !egress_deny.is_empty() {
            let mut allow = Vec::with_capacity(egress_allow.len());
            for host in egress_allow {
                match crate::kernel_db::validate_egress_host(host) {
                    Ok(normalized) => allow.push(normalized),
                    Err(e) => return KjResult::Err(format!("kj context set: {e}")),
                }
            }
            let mut deny = Vec::with_capacity(egress_deny.len());
            for host in egress_deny {
                match crate::kernel_db::validate_egress_host(host) {
                    Ok(normalized) => deny.push(normalized),
                    Err(e) => return KjResult::Err(format!("kj context set: {e}")),
                }
            }
            if let Err(refusal) = self.require_authority(target_id, caller, crate::kernel_db::GovernedAct::Egress) {
                return KjResult::Err(format!("kj context set: {refusal}"));
            }
            cfg.egress = Some(EgressAssignment { allow, deny, caller_actor: caller.actor_id });
        }

        match self.apply_context_config(target_id, &cfg).await {
            Ok(changes) if changes.is_empty() => {
                KjResult::ok("no changes specified".to_string())
            }
            Ok(changes) => {
                let mut msg = format!("updated: {}", changes.join(", "));
                if let Some(line) = cfg.cwd_spec.as_deref().and_then(|cwd| crate::runtime::shell_state::root_cwd_line(target_id, cwd)) {
                    msg.push('\n');
                    msg.push_str(&line);
                }
                KjResult::ok(msg)
            }
            Err(e) => KjResult::Err(format!("kj context set: {e}")),
        }
    }

    /// `kj context unset [<ctx>] --env KEY` — remove an env var from a context.
    fn context_unset(
        &self,
        target_arg: Option<&str>,
        env_key: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let db = self.kernel_db().lock();
        let target_id = match super::refs::resolve_context_arg(target_arg, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj context unset: {e}")),
        };

        if let Some(key) = env_key {
            match db.delete_context_env(target_id, key) {
                Ok(true) => KjResult::ok(format!("unset env {key}")),
                Ok(false) => KjResult::Err(format!("kj context unset: env var '{}' not set", key)),
                Err(e) => KjResult::Err(format!("kj context unset: {e}")),
            }
        } else {
            KjResult::Err("kj context unset: requires --env KEY".to_string())
        }
    }

    /// `kj context hydrate [<ctx>] --window <N> [--mark <block>]` / `--clear` —
    /// set or clear the `[0, marker] ∪ last-N` conversation hydration window.
    /// `mark` defaults to the current tail; `--clear` restores full hydration.
    fn context_hydrate(
        &self,
        target_arg: Option<&str>,
        window: Option<u32>,
        mark: Option<&str>,
        clear: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(target_arg, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context hydrate: {e}")),
            }
        };

        if clear {
            return match self.kernel_db().lock().clear_hydration_policy(target_id) {
                Ok(0) => KjResult::ok("hydration window already unset".to_string()),
                Ok(_) => {
                    KjResult::ok("hydration window cleared — hydrating everything".to_string())
                }
                Err(e) => KjResult::Err(format!("kj context hydrate: {e}")),
            };
        }

        let Some(window) = window else {
            return KjResult::Err(
                "kj context hydrate: --window <N> is required (or --clear)".to_string(),
            );
        };

        // window 0 → prefix-only → the just-inserted user prompt (which lives in
        // the tail) never reaches the wire; the turn answers a prompt the model
        // can't see, or 400s on an assistant-final / empty messages array. The
        // sliding tail must keep at least the triggering turn.
        if window == 0 {
            return KjResult::Err(
                "kj context hydrate: --window must be ≥ 1 (0 would drop the current turn \
                 from the wire); use --clear to hydrate everything"
                    .to_string(),
            );
        }

        // The prefix marker: an explicit `--mark` block key, or the context's
        // current tail (pin everything up to now).
        let marker = match mark {
            Some(key) => match BlockId::from_key(key) {
                Some(id) => {
                    // A parseable but non-existent marker would persist durably
                    // and then fail-safe to the whole log every turn — the cost
                    // guard silently OFF forever. Validate it lives in THIS
                    // context before persisting.
                    match self.block_store().get_block_snapshot(target_id, &id) {
                        Ok(Some(_)) => id,
                        Ok(None) => {
                            return KjResult::Err(format!(
                                "kj context hydrate: --mark block '{key}' is not in this context"
                            ));
                        }
                        Err(e) => {
                            return KjResult::Err(format!(
                                "kj context hydrate: could not verify --mark block '{key}': {e}"
                            ));
                        }
                    }
                }
                None => {
                    return KjResult::Err(format!(
                        "kj context hydrate: invalid --mark block id '{key}'"
                    ));
                }
            },
            None => match self.block_store().last_block_id(target_id) {
                Some(id) => id,
                None => {
                    return KjResult::Err(
                        "kj context hydrate: context has no blocks to anchor the prefix marker"
                            .to_string(),
                    );
                }
            },
        };

        match self
            .kernel_db()
            .lock()
            .set_hydration_policy(target_id, marker, window)
        {
            Ok(()) => KjResult::ok_with_data(
                format!("hydration window set — prefix ≤ {marker}, tail {window} blocks"),
                serde_json::json!({
                    "context_id": target_id.to_hex(),
                    "marker": marker.to_key(),
                    "window": window,
                }),
            ),
            Err(e) => KjResult::Err(format!("kj context hydrate: {e}")),
        }
    }

    /// `kj context log [<ctx>]` — show fork lineage from context up to root.
    fn context_log(&self, target_arg: Option<&str>, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();

        let target_id = match super::refs::resolve_context_arg(target_arg, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj context log: {e}")),
        };

        match db.fork_lineage(target_id) {
            Ok(lineage) => {
                let bound = context_bindings(&db, lineage.iter().map(|(row, _)| row));
                let text = format_fork_lineage(&lineage, caller.context_id, &bound);
                let handles = context_handles(lineage.iter().map(|(row, _)| row));
                KjResult::ok_with_data(text, handles)
            }
            Err(e) => KjResult::Err(format!("kj context log: {e}")),
        }
    }

    /// `kj context archive <ctx>` — retain one context outside the active set. `Destroy`-classed
    /// (`kj/effect.rs`); the dispatcher latches an unconfirmed call
    /// before this handler runs.
    ///
    /// Recurses into nothing but the context's judge shadows, which the same
    /// transaction archives. Other children keep their `forked_from` and
    /// their own state, so a lineage stays walkable after most of it is
    /// archived (`docs/issues.md`, "Managing roots").
    async fn context_archive(&self, ctx_ref: &str, caller: &KjCaller) -> KjResult {
        let (target_id, target_label) = {
            let db = self.kernel_db().lock();
            let target_id =
                match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj context archive: {e}")),
                };
            let label = match db.get_context(target_id) {
                Ok(Some(row)) => row.label.unwrap_or_else(|| target_id.short()),
                Ok(None) => {
                    return KjResult::Err(format!(
                        "kj context archive: context {} not found",
                        target_id.short()
                    ));
                }
                Err(error) => {
                    return KjResult::Err(format!(
                        "kj context archive: could not read context {}: {error}",
                        target_id.short()
                    ));
                }
            };
            (target_id, label)
        };
        let person = match self.caller_is_live_root(caller) {
            Ok(person) => person,
            Err(e) => return KjResult::Err(format!("kj context archive: {e}")),
        };
        if !person && let Err(denied) = self.require_cap(caller, crate::mcp::Capability::Operator, "context") {
            match self.kernel_db().lock().may_archive_direct_kohai(target_id, caller.context_id, caller.actor_id) {
                Ok(true) => {}
                Ok(false) => return denied,
                Err(e) => return KjResult::Err(format!("kj context archive: could not check the senpai edge: {e}")),
            }
        }
        if let Err(why) = self.archive_refusal(target_id) {
            return KjResult::Err(format!("kj context archive: {why}"));
        }
        // Only the person whose console it is archives the console, while
        // that person is a live root; after that, any live person may. The
        // archive write checks it again and clears the pointer.
        match self.kernel_db().lock().console_archive_refusal(target_id, caller.actor_id) {
            Ok(None) => {}
            Ok(Some(why)) => return KjResult::Err(format!("kj context archive: refused — {why}")),
            Err(e) => return KjResult::Err(format!("kj context archive: {e}")),
        }
        // A nested archive from an rc lifecycle (an archive bucket retiring
        // its context's kohai) is checked with the seat — the context whose
        // lifecycle runs — as the actor, not whoever started the lifecycle:
        // the seat may archive only its own kohai.
        let in_rc_lifecycle = caller.privileged && caller.rc_depth > 0;
        let authority = if in_rc_lifecycle {
            self.require_lifecycle_authority(target_id, caller, crate::kernel_db::GovernedAct::Archive)
        } else {
            self.require_authority(target_id, caller, crate::kernel_db::GovernedAct::Archive).map(|_| ())
        };
        // A lineage with no live root has nobody above it to archive it, so
        // any live person may. A broken lineage (a senpai cycle, a missing
        // senpai) is a fault and refuses.
        let authority = match authority {
            Err(refusal) if person && !in_rc_lifecycle => match self.kernel_db().lock().live_lineage_root(target_id) {
                Ok(None) => Ok(()),
                Ok(Some(_)) => Err(refusal),
                Err(e) => Err(format!("could not read the lineage root of {target_label}: {e}")),
            },
            other => other,
        };
        if let Err(refusal) = authority {
            return KjResult::Err(format!("kj context archive: {refusal}"));
        }

        match self.kernel_db().lock().held_drift_refusal(target_id) {
            Ok(None) => {}
            Ok(Some(why)) => return KjResult::Err(format!("kj context archive: {why}")),
            Err(e) => return KjResult::Err(format!("kj context archive: {e}")),
        }
        if let Err(e) = self.run_archive_lifecycle(target_id, caller).await {
            return KjResult::Err(format!("kj context archive: {target_label} stays live: {e}"));
        }

        let (archived, shadows) = {
            let db = self.kernel_db().lock();
            match db.archive_with_shadows_by(target_id, Some(caller.actor_id)) {
                Ok(v) => {
                    let shadows: Vec<String> = v.shadows.iter().map(|id| {
                        let kind = db.get_context(*id).ok().flatten().and_then(|row| db.shadow_kind(&row).ok().flatten());
                        format!("{} shadow {}", kind.as_deref().unwrap_or("context"), db.context_name(*id))
                    }).collect();
                    (v, shadows)
                }
                Err(e) => return KjResult::Err(format!("kj context archive: {e}")),
            }
        };

        // The in-memory drift router must agree with the row, or an active
        // session can write a drift op that resurrects the context.
        self.archived_in_router(std::iter::once(target_id).chain(archived.shadows.iter().copied()));

        let mut msg = if archived.context {
            format!("archived {target_label}")
        } else {
            format!("{target_label} already archived")
        };
        if !shadows.is_empty() {
            msg.push_str(&format!("; archived its {}", shadows.join(", ")));
        }
        KjResult::ok(msg)
    }

    /// Why `target` may not be archived by any verb, whoever asks
    /// ([`crate::kernel_db::KernelDb::archive_refusal`]). `kj context
    /// archive` and the demote ladder's archive step both check it before
    /// they run anything; the archive write checks it again.
    fn archive_refusal(&self, target: ContextId) -> Result<(), String> {
        match self.kernel_db().lock().archive_refusal(target) {
            Ok(None) => Ok(()),
            Ok(Some(why)) => Err(why),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Run `target`'s `archive` rc lifecycle while it is still live. An
    /// already archived context admits no work and runs nothing. Script
    /// failures are recorded by the lifecycle and are not errors here;
    /// cancellation and a lifecycle that cannot settle are, and the caller
    /// leaves the context live.
    pub(crate) async fn run_archive_lifecycle(&self, target: ContextId, caller: &KjCaller) -> Result<(), String> {
        let Ok(admission) = self.kernel().admit_context(target) else { return Ok(()) };
        // Boxed: an inline lifecycle future would grow every `kj context`
        // dispatch future past the default test-thread stack.
        let lifecycle = Box::pin(crate::rc::run(
            self,
            crate::rc::RcInvocation::new(crate::rc::VERB_ARCHIVE, &admission, &caller.cancel),
            caller,
        ))
        .await;
        if caller.cancel.is_cancelled() {
            return Err("its archive lifecycle was cancelled".to_string());
        }
        lifecycle.map_err(|e| format!("its archive lifecycle could not settle: {e}"))
    }

    /// `kj context archive --children [<parent>] [--performer <character>]`:
    /// archive each live child of the parent (a context forked from it),
    /// optionally only those one character performs, each through
    /// [`Self::context_archive`].
    async fn context_archive_children(
        &self,
        parent_ref: Option<&str>,
        performer: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let (children, performer) = {
            let db = self.kernel_db().lock();
            let performer = match performer.map(|name| db.get_character_by_name(name).map(|row| (name, row))).transpose() {
                Ok(None) => None,
                Ok(Some((_, Some(row)))) => Some(row.principal_id),
                Ok(Some((name, None))) => return KjResult::Err(format!(
                    "kj context archive --children: no character named '{name}'; `kj character list` names them"
                )),
                Err(e) => return KjResult::Err(format!("kj context archive --children: {e}")),
            };
            let parent = match super::refs::resolve_context_arg(parent_ref, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context archive --children: {e}")),
            };
            match db.fork_children(parent) {
                Ok(children) => (children, performer),
                Err(e) => return KjResult::Err(format!("kj context archive --children: {e}")),
            }
        };
        let mut archived = Vec::new();
        for child in children.into_iter().filter(|c| performer.is_none_or(|p| c.performer == Some(p))) {
            let result = Box::pin(self.context_archive(&child.context_id.to_hex(), caller)).await;
            if !result.is_ok() {
                return result;
            }
            archived.push(child.label.unwrap_or_else(|| child.context_id.short()));
        }
        if archived.is_empty() {
            return KjResult::ok("no live children to archive".to_string());
        }
        KjResult::ok(format!("archived {}", archived.join(", ")))
    }

    /// Copy `predecessor`'s conversation into the new `successor` document
    /// for `kj context rotate --migrate`: every block except system
    /// instructions, rc traces and unsent drafts, thinned by `drop`. Blocks left open
    /// are closed in the successor. Runs before the successor's rows exist,
    /// as a fork's copy does.
    fn migrate_conversation(
        &self,
        predecessor: ContextId,
        successor: ContextId,
        drop: Option<crate::blocks::DropSpec>,
    ) -> Result<crate::blocks::DropReport, String> {
        let store = self.block_store();
        let instructions = store
            .block_snapshots(predecessor)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|b| {
                (b.role == kaijutsu_types::Role::System && b.kind == kaijutsu_types::BlockKind::Text)
                    || b.kind == kaijutsu_types::BlockKind::Trace
            })
            .map(|b| b.id.to_key())
            .collect();
        let filter = crate::blocks::ForkBlockFilter { exclude_block_ids: instructions, drop, ..Default::default() };
        let report = store
            .fork_document_filtered(predecessor, successor, kaijutsu_types::now_millis(), &filter)
            .map_err(|e| e.to_string())?;
        store
            .abandon_open_blocks(successor, "left open in the predecessor when this context was rotated; nothing is being retried here")
            .map_err(|e| e.to_string())?;
        Ok(report)
    }

    /// Record in the successor what `kj context rotate --migrate` carried.
    fn note_handoff(
        &self,
        predecessor: ContextId,
        successor: ContextId,
        handoff: &str,
        name: &str,
        author: PrincipalId,
    ) -> Result<(), String> {
        let store = self.block_store();
        if store.get(successor).is_none() {
            store
                .create_document(successor, crate::block_store::DocumentKind::Conversation, None)
                .map_err(|e| e.to_string())?;
        }
        let body = format!(
            "<handoff from=\"{name}\" id=\"{}\">\n{handoff}\n\n\
             Read earlier blocks with: `kj block list -c '{}'` or `kj search '<query>'`\n</handoff>",
            predecessor.short(),
            predecessor.to_hex(),
        );
        let after = store.last_block_id(successor);
        store
            .insert_block_as(
                successor,
                None,
                after.as_ref(),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Notification,
                body,
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(author),
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn note_migration(&self, predecessor: ContextId, successor: ContextId, report: &crate::blocks::DropReport, name: &str) -> Result<(), String> {
        let store = self.block_store();
        let mut note = format!(
            "Rotated from '{name}' ({}) and migrated its conversation; its system instructions stayed behind, \
             and this context's create lifecycle wrote fresh ones.",
            predecessor.short()
        );
        if let Some(dropped) = report.note() {
            note.push_str(&format!(" It {dropped}."));
        }
        let after = store.last_block_id(successor);
        store
            .insert_block_as(
                successor,
                None,
                after.as_ref(),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Notification,
                note,
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Carry a summary and the recent conversation of `predecessor` into the
    /// new `successor` document for `kj context rotate --compact`, as
    /// `kj fork --compact` does. The selection, the summary, and the copy all
    /// come from one version of the predecessor's blocks, and the model call
    /// runs before the successor's document exists: a failed summary leaves
    /// nothing behind. The summary block comes first in the successor.
    async fn compact_conversation(
        &self,
        predecessor: &ContextRow,
        performer: Option<PrincipalId>,
        successor: ContextId,
        keep: usize,
        caller: &KjCaller,
    ) -> Result<CompactCarry, String> {
        let source = predecessor.context_id;
        let store = self.block_store();
        let (version, blocks) = {
            let entry = store.get(source).ok_or("the predecessor's document is missing")?;
            (entry.doc.version(), entry.doc.blocks_ordered())
        };
        let selection = select_compact_tail(&blocks, keep);

        let mut instruction_path = None;
        let summary = if selection.earlier.is_empty() {
            None
        } else {
            let performer = performer.ok_or("a context with no performer has no distill slot to write the summary")?;
            let sheet = self.kernel_db().lock().get_character(performer).map_err(|e| e.to_string())?
                .ok_or_else(|| format!("performer {} has no character sheet, so no rc directory names its rotation instruction", performer.short()))?;
            let rc_dir = crate::rc::performer_rc_dir(&sheet)?;
            let instruction = crate::config_seed::load_rotation_prompt(self.kernel().vfs().as_ref(), &rc_dir)
                .await
                .map_err(|e| format!("rotation instruction: {e}"))?;
            instruction_path = Some(instruction.path);
            Some(self.summarize_for_rotation(source, selection.earlier.clone(), instruction.body).await?)
        };
        let omitted_turns = summary.as_ref().map_or(0, |(_, omitted)| *omitted);

        let filter = crate::blocks::ForkBlockFilter {
            exclude_block_ids: blocks.iter().filter(|b| !selection.carried.contains(&b.id)).map(|b| b.id.to_key()).collect(),
            ..Default::default()
        };
        store
            .fork_document_filtered_checked(source, successor, kaijutsu_types::now_millis(), &filter, Some(version))
            .map_err(|e| e.to_string())?;
        store
            .abandon_open_blocks(successor, "left open in the predecessor when this context was rotated; nothing is being retried here")
            .map_err(|e| e.to_string())?;
        if let Some((summary, _)) = &summary {
            // The summary is the performer's, as a compact fork's is; the
            // successor's `created_by` names the requester
            // (`docs/approval-identity.md`, "Three identities").
            let id = store
                .insert_drift_block_as(
                    successor,
                    None,
                    None,
                    summary,
                    source,
                    self.bound_model_name(source),
                    kaijutsu_types::DriftKind::Distill,
                    Some(performer.unwrap_or(caller.actor_id)),
                )
                .map_err(|e| format!("failed to insert the summary: {e}"))?;
            store.move_block(successor, &id, None).map_err(|e| format!("failed to order the summary: {e}"))?;
        }
        Ok(CompactCarry {
            turns: selection.turns,
            summarized: summary.is_some(),
            omitted_turns,
            instruction_path,
            left_out: selection.left_out,
        })
    }

    /// Record in the successor what `kj context rotate --compact` carried.
    fn note_compaction(&self, predecessor: ContextId, successor: ContextId, carry: &CompactCarry, name: &str) -> Result<(), String> {
        let store = self.block_store();
        let note = compaction_note(name, &predecessor.short(), carry);
        let after = store.last_block_id(successor);
        store
            .insert_block_as(
                successor,
                None,
                after.as_ref(),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Notification,
                note,
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `kj context rotate [<ctx>]` — replace a context with a fresh successor
    /// (`docs/character.md`).
    ///
    /// Creates an unlabeled successor with fresh character slots, copied
    /// env/cwd, and runs its `create` lifecycle. If it gains a usable loadout,
    /// archives the predecessor (after its `archive` lifecycle), reparents live
    /// kohai, and moves label/ring seat/`handoff_ctx`/`root_ctx`. Supports
    /// `--migrate` (copy conversation without old system prompt) and `--compact`
    /// (summary + last `--keep` turns). Handoff logs have no performer and swap
    /// `characters.handoff_ctx` without a loadout check.
    async fn context_rotate(&self, ctx_ref: Option<&str>, migrate: Option<&[String]>, compact: Option<usize>, handoff: Option<&str>, caller: &KjCaller) -> KjResult {
        let (predecessor, character, handoff_owner) = {
            let db = self.kernel_db().lock();
            let id = match super::refs::resolve_context_arg(ctx_ref, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let named = match db.get_context(id) {
                Ok(Some(row)) => row,
                Ok(None) => return KjResult::Err(format!("kj context rotate: context {} not found", id.short())),
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let character = match db.context_character(id) {
                Ok(character) => character,
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let handoff_owner = match db.list_characters(true) {
                Ok(sheets) => sheets.into_iter().find(|sheet| sheet.handoff_ctx == Some(id)),
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            (named, character, handoff_owner)
        };
        let name = predecessor.label.clone().unwrap_or_else(|| predecessor.context_id.short());
        if predecessor.is_archived() {
            return KjResult::Err(format!("kj context rotate: {name} is archived; rotate a live context"));
        }
        // Rotation archives the predecessor at its last step; refuse before
        // the successor and its lifecycle run.
        match self.kernel_db().lock().held_drift_refusal(predecessor.context_id) {
            Ok(None) => {}
            Ok(Some(why)) => return KjResult::Err(format!("kj context rotate: {why}")),
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        let placement = match (&character, &handoff_owner) {
            (Some(character), _) => {
                // Check senpai-kohai authority, plus allow the context's own performer.
                if character.principal_id != caller.actor_id {
                    // A rotation from an rc lifecycle is checked with the seat
                    // whose lifecycle runs as the actor, as archive is.
                    let in_rc_lifecycle = caller.privileged && caller.rc_depth > 0;
                    let authority = if in_rc_lifecycle {
                        self.require_lifecycle_authority(predecessor.context_id, caller, crate::kernel_db::GovernedAct::Rotate)
                    } else {
                        self.require_authority(predecessor.context_id, caller, crate::kernel_db::GovernedAct::Rotate).map(|_| ())
                    };
                    if let Err(refusal) = authority {
                        return KjResult::Err(format!("kj context rotate: {refusal}; its performer may also rotate it"));
                    }
                }
                CharacterPlacement::Rotate { predecessor: predecessor.context_id }
            }
            (None, Some(owner)) => {
                // A fresh handoff log: its character, or a live root character, may start one.
                if owner.principal_id != caller.actor_id {
                    let root = self.kernel_db().lock().get_character(caller.actor_id);
                    match root {
                        Ok(Some(sheet)) if sheet.root && sheet.retired_at.is_none() => {}
                        Ok(_) => return KjResult::Err(format!(
                            "kj context rotate: only {} or a live root character may rotate its handoff log", owner.name
                        )),
                        Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
                    }
                }
                match predecessor.senpai_ctx {
                    Some(senpai) => CharacterPlacement::Senpai(senpai),
                    None => return KjResult::Err(format!(
                        "kj context rotate: {name} has no senpai for its successor to answer to; \
                         `kj context set <ctx> --senpai <ctx>` gives it one"
                    )),
                }
            }
            (None, None) => return KjResult::Err(format!(
                "kj context rotate: {name} has no performer and is no character's handoff log, \
                 so there is no character to give a successor to"
            )),
        };
        let is_handoff_log = matches!(placement, CharacterPlacement::Senpai(_));
        // Claim the context after the authority above and before anything
        // moves. The check and the claim are one atomic act, so a second
        // rotation is refused with no successor created and nothing detached,
        // and only a caller who may rotate learns that one is under way.
        let Some(reservation) = self.kernel().turns().try_reserve_rotation(predecessor.context_id) else {
            return KjResult::Err(format!(
                "kj context rotate: {name} already has a rotation in progress; it must finish first"
            ));
        };
        // The row read above may be stale: an archive can land between it and
        // this claim. Refuse before any side effect when the predecessor is no
        // longer live, whatever archived it.
        match self.kernel_db().lock().get_context(predecessor.context_id) {
            Ok(Some(row)) if !row.is_archived() => {}
            Ok(Some(_)) => return KjResult::Err(format!(
                "kj context rotate: {name} was archived before this rotation could start; nothing changed"
            )),
            Ok(None) => return KjResult::Err(format!(
                "kj context rotate: {name} has no row any more; nothing changed"
            )),
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        // The reservation is free, so no rotation of this context is running
        // and no turn will settle one: a recorded rotation is one whose turn
        // ended without settling it. Abandon it before starting another.
        if let Some(stale) = self.orphaned_rotation_of(predecessor.context_id) {
            let tracks = self.attached_tracks(predecessor.context_id).unwrap_or_default();
            self.abandon_orphaned_rotation(predecessor.context_id, stale, &tracks, "was never settled; its turn ended first");
        }

        // Resolve the drop before anything is created, so a bad entry
        // refuses cleanly.
        let migration = match migrate {
            None => None,
            Some(entries) => {
                let default: Vec<String> = super::fork::MIGRATE_DROP.iter().map(|e| e.to_string()).collect();
                let entries = if entries.is_empty() { &default[..] } else { entries };
                match self.resolve_drop(predecessor.context_id, entries) {
                    Ok(drop) => Some(drop),
                    Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
                }
            }
        };

        let successor_id = ContextId::new();
        // The carried conversation is copied before the successor's rows,
        // which accept an existing document. Until the rows exist, a failure
        // deletes the copy, which no context would own.
        let migrated = match migration {
            None => None,
            Some(drop) => match self.migrate_conversation(predecessor.context_id, successor_id, drop) {
                Ok(report) => Some(report),
                Err(e) => {
                    let copy = self.discard_unowned_document(successor_id);
                    return KjResult::Err(format!("kj context rotate: could not carry the conversation: {e}; {copy}{name} stays live"));
                }
            },
        };
        let compacted = match compact {
            None => None,
            Some(keep) => match self.compact_conversation(&predecessor, character.as_ref().map(|c| c.principal_id), successor_id, keep, caller).await {
                Ok(carry) => Some(carry),
                Err(e) => {
                    let copy = self.discard_unowned_document(successor_id);
                    return KjResult::Err(format!("kj context rotate: could not compact the conversation: {e}; {copy}{name} stays live"));
                }
            },
        };
        let parent = predecessor.forked_from;
        let successor = ContextRow {
            context_id: successor_id,
            label: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: caller.principal_id,
            fork_kind: None,
            archived_at: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            performer: None, senpai_ctx: None, persona: None, board_id: None,
            ..predecessor.clone()
        };
        let admission = {
            let db = self.kernel_db().lock();
            let inserted = db.in_transaction(|db| {
                insert_new_context_rows(db, &successor, placement)?;
                db.copy_context_env(predecessor.context_id, successor_id)?;
                db.copy_context_egress(predecessor.context_id, successor_id)?;
                db.copy_context_controls(predecessor.context_id, successor_id)?;
                db.set_context_env(successor_id, "ROTATED_FROM", &predecessor.context_id.to_hex())?;
                db.record_rotation_start(predecessor.context_id, successor_id)?;
                // The env copy carries a predecessor's own mark; only a
                // migration or a compaction sets it.
                if migrated.is_some() || compacted.is_some() {
                    db.set_context_env(successor_id, "ROTATED_MIGRATED", "1")?;
                } else {
                    db.delete_context_env(successor_id, "ROTATED_MIGRATED")?;
                }
                if handoff.is_some() {
                    db.set_context_env(successor_id, "ROTATED_HANDOFF", "1")?;
                } else {
                    db.delete_context_env(successor_id, "ROTATED_HANDOFF")?;
                }
                if let Some(shell) = db.get_context_shell(predecessor.context_id)? {
                    db.upsert_context_shell(&ContextShellRow {
                        context_id: successor_id,
                        updated_at: kaijutsu_types::now_millis() as i64,
                        ..shell
                    })?;
                }
                Ok(())
            });
            if let Err(e) = inserted {
                drop(db);
                let copy = self.discard_unowned_document(successor_id);
                return KjResult::Err(format!("kj context rotate: {e}; {copy}{name} stays live"));
            }
            crate::runtime::admission::ContextAdmission::for_inserted(&successor)
        };
        // From here every stop before the commit abandons the attempt.
        let mut attempt = RotationAttempt::new(self, predecessor.context_id, successor_id);
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(successor_id, None, parent, caller.principal_id) {
                drop(drift);
                let fate = attempt.abandon();
                return KjResult::Err(format!("kj context rotate: {e}; {fate}{name} stays live"));
            }
        }

        if let Some(report) = &migrated
            && let Err(e) = self.note_migration(predecessor.context_id, successor_id, report, &name)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not note the migration in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }

        if let Some(carry) = &compacted
            && let Err(e) = self.note_compaction(predecessor.context_id, successor_id, carry, &name)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not note the compaction in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }

        // Rotation is a gap, not an overlap: the predecessor leaves its tracks
        // before the successor's `create` lifecycle attaches the same performer.
        // A plain detach keeps the attachment rows the successor copied. The
        // abandon attaches the predecessor to the tracks it left, a partial
        // detach included.
        if let Err(e) = self.detach_from_scheduler(predecessor.context_id, &mut attempt.left).await {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: the successor {successor_id} ran no lifecycle; {fate}{name} stays live: {e}"
            ));
        }

        let lifecycle = crate::rc::run(
            self,
            crate::rc::RcInvocation { parent, ..crate::rc::RcInvocation::new("create", &admission, &caller.cancel) },
            caller,
        )
        .await;
        if caller.cancel.is_cancelled() {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: owner cancelled after creating successor {successor_id}; {fate}{name} stays live"
            ));
        }
        if let Err(e) = lifecycle {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: successor {successor_id} was created, but its rc create lifecycle could not settle; {fate}{name} stays live: {e}"
            ));
        }
        if let Some(brief) = handoff
            && let Err(e) = self.note_handoff(predecessor.context_id, successor_id, brief, &name, caller.actor_id)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not write the handoff brief in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }
        // A handoff log runs no tools, so it has no loadout to check.
        if !is_handoff_log {
            match self.has_usable_loadout(successor_id) {
                Ok(true) => {}
                Ok(false) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: the successor {successor_id} has no loadout after its create lifecycle, so {name} stays live; \
                         {fate}its Error blocks say why"
                    ));
                }
                Err(e) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: could not read the successor's loadout; {fate}{name} stays live: {e}"
                    ));
                }
            }
            match self.bound_with_nothing_loaded(successor_id, caller.principal_id).await {
                Ok(None) => {}
                Ok(Some(n)) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: the successor {successor_id} is bound to {n} tools with none loaded, \
                         so every turn would refuse; {fate}{name} stays live. Its create lifecycle needs a \
                         `kj tool load` line that worked; its Error blocks say why"
                    ));
                }
                Err(e) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: could not list the successor's bound tools or read its loads; {fate}{name} stays live: {e}"
                    ));
                }
            }
        }

        // Boxed: the rotation's tail carries the archive lifecycle and the
        // signoff branch, and every `kj context` dispatch future would hold
        // them inline otherwise — the same reason `run_archive_lifecycle` boxes
        // its lifecycle. A test thread's stack is small.
        Box::pin(self.rotate_after_successor(
            &predecessor, &name, is_handoff_log, caller, reservation, attempt,
        ))
        .await
    }

    /// The tail of `kj context rotate`, after the successor exists, its
    /// `create` lifecycle ran, and its handoff brief is written.
    ///
    /// A rotation this context starts inside its own running turn defers the
    /// rest to that turn's end (`docs/contexts.md`, "Rotation, handoffs, and
    /// archive"): the turn takes one signoff inference with only `done`
    /// offered, and its end runs the archive lifecycle and commits. Nothing
    /// moves before then, so the label, ring seat, and handoff pointer never
    /// name a successor that does not answer yet. Otherwise the archive
    /// lifecycle runs while the predecessor is live and the rotation commits
    /// after it, as `kj context archive` would.
    ///
    /// The reservation claims the predecessor for this rotation. A turn that
    /// takes the signoff owns it until its end; the immediate path keeps it
    /// through the commit and releases it when this returns. The attempt
    /// goes with the reservation: a deferred rotation's settlement abandons
    /// or commits it.
    async fn rotate_after_successor(
        &self,
        predecessor: &ContextRow,
        name: &str,
        is_handoff_log: bool,
        caller: &KjCaller,
        reservation: crate::runtime::turn_state::RotationReservation,
        attempt: RotationAttempt<'_>,
    ) -> KjResult {
        use crate::runtime::turn_state::SignoffAsk;
        let successor_id = attempt.successor;
        let _reservation = match self.ask_running_turn_to_sign_off(
            predecessor, successor_id, name, caller, reservation,
        ) {
            SignoffAsk::Taken => {
                attempt.deferred();
                return self.rotation_under_way_result(predecessor, successor_id, name, is_handoff_log);
            }
            SignoffAsk::Idle(reservation) => reservation,
        };

        // The predecessor's archive lifecycle runs while it is still live,
        // as `kj context archive` runs it; the rotation commits after it.
        if let Err(e) = self.run_archive_lifecycle(predecessor.context_id, caller).await {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: {e}; {fate}{name} stays live. \
                 Scripts its archive lifecycle already ran keep their effects, and a retry runs it again"
            ));
        }
        if caller.cancel.is_cancelled() {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: owner cancelled before committing successor {successor_id}; \
                 {fate}{name} stays live, and its archive lifecycle already ran"
            ));
        }
        let moved = match self.hand_over_to_successor(predecessor.context_id, successor_id, predecessor.label.as_deref()) {
            Ok((moved, label_error)) => {
                attempt.committed();
                match label_error {
                    None => moved,
                    // The row is committed by now; a restart converges the label.
                    Some(error) => return KjResult::Err(format!(
                        "kj context rotate: rotated in the database but the live label index failed to update ({error}); a kernel restart will converge"
                    )),
                }
            }
            Err(e) => {
                let fate = attempt.abandon();
                return KjResult::Err(format!(
                    "kj context rotate: {e}; {fate}{name} stays live, and its archive lifecycle already ran"
                ));
            }
        };

        let mut msg = format!(
            "Rotated {name}: predecessor {} is now archived.\nSuccessor: {}",
            predecessor.context_id.to_hex(),
            successor_id.to_hex()
        );
        if moved > 0 {
            msg.push_str("\nThe character's handoff log now points at the successor.");
        }
        // Say so when the successor has no model.
        let no_model = self.successor_no_model_notice(is_handoff_log, successor_id);
        if let Some(line) = &no_model {
            msg.push('\n');
            msg.push_str(line);
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": successor_id.to_hex(),
            "rotated_from": predecessor.context_id.to_hex(),
            "no_model": no_model,
        }))
    }

    /// Give up a rotation that stopped before its commit. The successor is
    /// archived with its shadows, its track attachments are detached and
    /// deleted, and its record in `context_rotations` goes in the same
    /// transaction; its blocks stay for inspection. Its archive lifecycle
    /// does not run: it never took the predecessor's place. When the
    /// predecessor is still live, it is attached again to the `reattach`
    /// tracks, queued after the successor's detach. Returns what happened to
    /// the successor for the caller's message, ending in "; ".
    pub(crate) fn abandon_rotation(&self, predecessor: ContextId, successor: ContextId, reattach: &[String]) -> String {
        let archived = self.kernel_db().lock().abandon_rotation(successor);
        let fate = match archived {
            Ok(archived) => {
                let gone: Vec<ContextId> = std::iter::once(successor).chain(archived.shadows).collect();
                self.archived_in_router(gone.iter().copied());
                self.delete_persisted_attachments(gone);
                format!("archived the successor {successor}; ")
            }
            Err(e) => {
                tracing::error!(successor = %successor.short(), "could not archive the successor of an abandoned rotation: {e}");
                format!("could not archive the successor {successor} ({e}), which stays live; ")
            }
        };
        if !reattach.is_empty() {
            let live = self.kernel_db().lock().get_context(predecessor);
            match live {
                Ok(Some(row)) if !row.is_archived() => self.attach_from_rows(predecessor, Some(reattach)),
                Ok(_) => {}
                Err(e) => tracing::error!(
                    predecessor = %predecessor.short(),
                    "could not read the predecessor of an abandoned rotation, so it is not attached to its tracks again: {e}"
                ),
            }
        }
        fate
    }

    /// Abandon every rotation `context_rotations` still records: one the
    /// kernel stopped in the middle of, or a deferred one whose turn ended
    /// without settling it. The kernel calls this at start, before any
    /// context is attached to a track, so nothing is attached again. Each
    /// predecessor gets a notice in its log saying so.
    pub(crate) fn abandon_unfinished_rotations(&self) -> Result<Vec<ContextId>, String> {
        let unfinished = self.kernel_db().lock().unfinished_rotations().map_err(|e| e.to_string())?;
        let mut abandoned = Vec::new();
        for (predecessor, successor) in unfinished {
            self.abandon_orphaned_rotation(predecessor, successor, &[], "did not finish before the kernel stopped");
            abandoned.push(successor);
        }
        Ok(abandoned)
    }

    /// Abandon a rotation nothing is running any more and say so in the
    /// predecessor's log. `cause` finishes the sentence "The rotation to
    /// <successor> ...".
    fn abandon_orphaned_rotation(&self, predecessor: ContextId, successor: ContextId, reattach: &[String], cause: &str) {
        let fate = self.abandon_rotation(predecessor, successor, reattach);
        tracing::warn!(
            predecessor = %predecessor.short(),
            successor = %successor.short(),
            "abandoned a rotation that never committed: {fate}"
        );
        if !self.block_store().contains(predecessor)
            && let Err(e) = self.block_store().load_one_from_db(predecessor)
        {
            tracing::error!(predecessor = %predecessor.short(), "could not load the log to note the abandoned rotation: {e}");
        }
        self.record_rotation_notice(
            predecessor,
            &format!("The rotation to {successor} {cause}; {fate}this context stays live."),
        );
    }

    /// Settle the loose ends of a `rotate` lifecycle the beat scheduler ran
    /// for `context` after detaching it at its rotate horizon. A rotation
    /// that committed archived the context, and one a running turn settles
    /// later holds the context's reservation; for any other ending (a
    /// failed rotation, a script that never rotates, a rotation row no
    /// turn will settle), the context goes back on its tracks. An attach
    /// never rewinds a pulse, so a context the scheduler still holds keeps
    /// its own.
    pub(crate) fn attach_after_rotate_verb(&self, context: ContextId) {
        let Some(_reservation) = self.kernel().turns().try_reserve_rotation(context) else {
            return;
        };
        let tracks = match self.attached_tracks(context) {
            Ok(tracks) => tracks,
            Err(e) => {
                tracing::error!(context = %context.short(), "the context may stay off its tracks after its rotate lifecycle: {e}");
                return;
            }
        };
        if let Some(successor) = self.orphaned_rotation_of(context) {
            self.abandon_orphaned_rotation(context, successor, &tracks, "was never settled; its turn ended first");
            return;
        }
        let live = self.kernel_db().lock().get_context(context);
        match live {
            Ok(Some(row)) if !row.is_archived() => self.attach_from_rows(context, None),
            Ok(_) => {}
            Err(e) => tracing::error!(context = %context.short(), "could not read the context to attach it after its rotate lifecycle: {e}"),
        }
    }

    /// The successor of a rotation recorded for `predecessor`. The caller
    /// holds the predecessor's rotation reservation, so no rotation runs
    /// and no turn will settle one: a row is left over.
    fn orphaned_rotation_of(&self, predecessor: ContextId) -> Option<ContextId> {
        match self.kernel_db().lock().pending_rotation_successor(predecessor) {
            Ok(successor) => successor,
            Err(e) => {
                tracing::error!(predecessor = %predecessor.short(), "could not read the predecessor's recorded rotation: {e}");
                None
            }
        }
    }

    /// Ask `predecessor`'s running turn to take a signoff call before the
    /// rotation commits, and record what that turn's end must settle.
    ///
    /// Only a rotation asked from the predecessor's own context defers: the
    /// signoff call belongs to the turn running there. A rotation asked from
    /// anywhere else, or with no turn holding that context's conversation
    /// lock, takes the immediate path under the reservation it passes in. A
    /// shell in the context that is not the turn's own tool call asks the same
    /// way — a rotation under a running turn is what the turn cannot see — so
    /// the deferral follows the lock, not the caller's identity.
    fn ask_running_turn_to_sign_off(
        &self,
        predecessor: &crate::ContextRow,
        successor: ContextId,
        name: &str,
        caller: &KjCaller,
        reservation: crate::runtime::turn_state::RotationReservation,
    ) -> crate::runtime::turn_state::SignoffAsk {
        if caller.context_id != Some(predecessor.context_id) {
            return crate::runtime::turn_state::SignoffAsk::Idle(reservation);
        }
        self.kernel().turns().begin_rotation_signoff(
            predecessor.context_id,
            reservation,
            crate::runtime::turn_state::PendingRotation {
                predecessor: predecessor.context_id,
                successor,
                label: predecessor.label.clone(),
                name: name.to_string(),
                principal: caller.principal_id,
                actor: caller.actor_id,
                reviewer: caller.reviewer_id,
                session: caller.session_id,
            },
        )
    }

    /// The `kj context rotate` result for a rotation a running turn settles at
    /// its end: name the successor, what moves then, and what the turn's one
    /// signoff call offers.
    fn rotation_under_way_result(
        &self,
        predecessor: &crate::ContextRow,
        successor: ContextId,
        name: &str,
        is_handoff_log: bool,
    ) -> KjResult {
        let no_model = self.successor_no_model_notice(is_handoff_log, successor);
        let mut msg = format!(
            "Rotation of {name} is under way: successor {} is created and takes over when this turn ends, \
             archiving {} with its archive lifecycle. The label, ring seat, and handoff pointer move with it. \
             This turn gets one more call, offering only `done`: call it with your signoff.",
            successor.to_hex(),
            predecessor.context_id.to_hex()
        );
        if let Some(line) = &no_model {
            msg.push('\n');
            msg.push_str(line);
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": successor.to_hex(),
            "rotated_from": predecessor.context_id.to_hex(),
            "pending": true,
            "no_model": no_model,
        }))
    }

    /// Say when a successor has no model, for a rotation's result and the
    /// notice a deferred rotation writes. A handoff log runs no model.
    fn successor_no_model_notice(&self, is_handoff_log: bool, successor: ContextId) -> Option<String> {
        if is_handoff_log {
            return None;
        }
        match crate::model_resolution::context_model(&self.kernel_db().lock(), successor) {
            Ok(crate::model_resolution::ContextModelLookup::None(none)) => none.notice(),
            Ok(_) => None,
            Err(e) => Some(format!("could not read the context slots: {e}")),
        }
    }

    /// Archive `predecessor` and hand its place to `successor`: one
    /// transaction archives it with its shadows and moves the label, ring
    /// seat, `console_ctx`, `root_ctx`, and `handoff_ctx`, then the live
    /// router and label index follow.
    ///
    /// Returns how many handoff logs moved, and the live label index's failure
    /// when it has one: the rows are committed by then, and a kernel restart
    /// converges the index.
    fn hand_over_to_successor(
        &self,
        predecessor: ContextId,
        successor: ContextId,
        label: Option<&str>,
    ) -> Result<(usize, Option<String>), String> {
        let commit = self.kernel_db().lock().commit_rotation(predecessor, successor).map_err(|e| e.to_string())?;
        self.archived_in_router(commit.shadows.iter().copied());
        self.archived_in_router(std::iter::once(predecessor));
        self.delete_persisted_attachments(commit.shadows.iter().copied().chain(std::iter::once(predecessor)));
        self.attach_from_rows(successor, None);
        self.kernel().repls().rebind_context(predecessor, successor);
        let label_error = label.and_then(|label| {
            let mut drift = self.drift_router().write();
            drift.rename(successor, Some(label)).err().map(|e| e.to_string())
        });
        Ok((commit.handoffs_moved, label_error))
    }

    /// Settle a rotation a turn deferred to its end.
    ///
    /// The successor exists, its `create` lifecycle ran, and its handoff brief
    /// is in place. This runs the predecessor's `archive` lifecycle while it is
    /// still live, then hands its place to the successor, exactly as an
    /// immediate rotation does. The turn is over, so the outcome — either way —
    /// lands as a kernel notice in the predecessor's log, which archive keeps.
    ///
    /// The archive lifecycle gets a fresh cancellation token: a turn that was
    /// cancelled or failed still settles the rotation its caller asked for, and
    /// the lifecycle's scripts keep their own timeouts.
    pub(crate) async fn settle_rotation(
        &self,
        rotation: crate::runtime::turn_state::PendingRotation,
    ) -> Result<String, String> {
        use crate::runtime::turn_state::PendingRotation;
        let PendingRotation {
            predecessor, successor, label, name, principal, actor, reviewer, session,
        } = rotation;
        let caller = KjCaller {
            principal_id: principal,
            actor_id: actor,
            reviewer_id: reviewer,
            context_id: Some(predecessor),
            session_id: session,
            confirmed: false,
            rc_depth: 0,
            privileged: false,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let settled = self.settle_rotation_steps(&caller, predecessor, successor, label.as_deref(), &name).await;
        match settled {
            Ok(message) => {
                self.record_rotation_notice(predecessor, &message);
                Ok(message)
            }
            Err(message) => {
                self.record_rotation_notice(predecessor, &format!("The rotation of {name} did not settle: {message}"));
                Err(message)
            }
        }
    }

    /// The steps of [`Self::settle_rotation`], for one place that writes the
    /// outcome into the log whichever way they end.
    async fn settle_rotation_steps(
        &self,
        caller: &KjCaller,
        predecessor: ContextId,
        successor: ContextId,
        label: Option<&str>,
        name: &str,
    ) -> Result<String, String> {
        // The predecessor left its tracks when the rotation began.
        let mut attempt = RotationAttempt::new(self, predecessor, successor);
        match self.attached_tracks(predecessor) {
            Ok(tracks) => attempt.left = tracks,
            Err(e) => tracing::error!(predecessor = %predecessor.short(), "the predecessor of a settling rotation may stay off its tracks if it is abandoned: {e}"),
        }
        // Another writer archived the predecessor first. The commit refuses a
        // rotation whose predecessor is gone, so say why before running the
        // lifecycle. The row is read into a binding first: a match scrutinee's
        // database guard lives across the arms, and the abandon reads the
        // database again.
        let row = self.kernel_db().lock().get_context(predecessor);
        match row {
            Ok(Some(row)) if row.is_archived() => {
                let fate = attempt.abandon();
                return Err(format!(
                    "{fate}{name} was archived before the rotation could settle, so the successor {successor} takes over nothing"
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                let fate = attempt.abandon();
                return Err(format!("{fate}{name} has no row any more, so the successor {successor} takes over nothing"));
            }
            Err(e) => {
                let fate = attempt.abandon();
                return Err(format!("{fate}could not read {name}: {e}"));
            }
        }
        // Skip the predecessor's archive scripts if the successor is already
        // gone. The commit repeats this check inside the transaction in case
        // another writer archives the successor while the scripts run.
        let successor_check = self.kernel_db().lock().require_live_rotation_successor(predecessor, successor);
        if let Err(e) = successor_check {
            let fate = attempt.abandon();
            return Err(format!("{e}; {fate}{name} stays live and its archive lifecycle did not run"));
        }
        if let Err(e) = self.run_archive_lifecycle(predecessor, caller).await {
            let fate = attempt.abandon();
            return Err(format!(
                "{e}; {fate}{name} stays live. Scripts its archive lifecycle already ran keep their effects"
            ));
        }
        match self.hand_over_to_successor(predecessor, successor, label) {
            Ok((moved, label_error)) => {
                attempt.committed();
                // A turn queued behind this one would start on a context that
                // is archived now, and spend an inference its tools would
                // refuse. Stop it before its first call, as the rotation
                // stopped this one; input it accepted waits in the log.
                self.kernel().turns().interrupt(predecessor, false);
                let mut message = format!(
                    "--- End of context (archived) ---\nRotated {name}: predecessor {} is now archived.\nSuccessor: {}",
                    predecessor.to_hex(),
                    successor.to_hex()
                );
                if moved > 0 {
                    message.push_str("\nThe character's handoff log now points at the successor.");
                }
                if let Some(error) = label_error {
                    message.push_str(&format!(
                        "\nThe live label index did not take the new label ({error}); a kernel restart will converge."
                    ));
                }
                Ok(message)
            }
            Err(e) => {
                let fate = attempt.abandon();
                Err(format!(
                    "{name}'s rotation could not commit: {e}; {fate}{name} stays live, and its archive lifecycle already ran"
                ))
            }
        }
    }

    /// Write a settled rotation's outcome as a kernel notice in the
    /// predecessor's log. Archive keeps the log, so this outlives the context.
    /// A write fault is logged: the turn is over and there is no caller left.
    fn record_rotation_notice(&self, predecessor: ContextId, text: &str) {
        let store = self.block_store();
        if store.get(predecessor).is_none() {
            // A context with no conversation document has nowhere to write.
            return;
        }
        let after = store.last_block_id(predecessor);
        if let Err(e) = store.insert_block_as(
            predecessor,
            None,
            after.as_ref(),
            kaijutsu_types::Role::System,
            kaijutsu_types::BlockKind::Notification,
            text,
            kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain,
            Some(PrincipalId::system()),
        ) {
            tracing::error!(context = %predecessor.short(), "could not record the rotation's outcome: {e}");
        }
    }

    /// Whether the caller's actor is a live root character: a person's
    /// hands, which carry root privilege into any context.
    fn caller_is_live_root(&self, caller: &KjCaller) -> Result<bool, String> {
        let sheet = self.kernel_db().lock().get_character(caller.actor_id)
            .map_err(|e| format!("could not read the caller's character sheet: {e}"))?;
        Ok(sheet.is_some_and(|sheet| sheet.root && sheet.retired_at.is_none()))
    }

    /// Check placement/conclude authority (`docs/character.md`).
    ///
    /// - Live root characters need no capability and may act on anything except
    ///   concluding a root console or touching another live root's console.
    /// - Console callers need Operator and cannot demote/conclude root consoles or the console.
    /// - Other seats need Operator and cannot act on root consoles, the console, or their own contexts.
    /// Note: `who_answers_for` below builds the refusal suffix naming the senpai holder / lineage root.
    fn who_answers_for(&self, caller: &KjCaller) -> String {
        let Some(here) = caller.context_id else { return String::new() };
        let db = self.kernel_db().lock();
        let holder = db.senpai_holder(here).ok().flatten().map(|(_, performer)| performer);
        let root = db.lineage_root(here).ok();
        let mut names = Vec::new();
        if let Some(holder) = holder {
            names.push(format!("{}, who performs this context's senpai", db.name_for(holder)));
        }
        if let Some(root) = root.filter(|root| Some(*root) != holder) {
            names.push(format!("{}, this context's lineage root", db.name_for(root)));
        }
        names.into_iter().map(|name| format!("{name}, or ")).collect()
    }

    fn require_placement_authority(&self, verb: &str, target_id: ContextId, caller: &KjCaller) -> Result<(), KjResult> {
        let (row, target_is_root, console_owner, in_console) = {
            let db = self.kernel_db().lock();
            let read = || -> KernelDbResult<Option<(ContextRow, bool, Option<(PrincipalId, String, bool)>, bool)>> {
                let Some(row) = db.get_context(target_id)? else { return Ok(None) };
                let target_is_root = db.is_root_console(target_id)?;
                let owner = match db.console_owner(target_id)? {
                    Some(owner) => Some((owner, db.name_for(owner), db.is_live_person(owner)?)),
                    None => None,
                };
                let in_console = match caller.context_id {
                    Some(context) => db.is_console(context)?,
                    None => false,
                };
                Ok(Some((row, target_is_root, owner, in_console)))
            };
            match read() {
                Ok(Some(found)) => found,
                Ok(None) => return Err(KjResult::Err(format!("kj context {verb}: context {} not found", target_id.short()))),
                Err(e) => return Err(KjResult::Err(format!("kj context {verb}: {e}"))),
            }
        };
        let name = row.label.clone().unwrap_or_else(|| target_id.short());
        let refuse = |why: String| Err(KjResult::Err(format!("kj context {verb}: refused — {why}")));
        let human = match self.caller_is_live_root(caller) {
            Ok(human) => human,
            Err(e) => return refuse(e),
        };
        let what = if target_is_root {
            Some(format!("{name} is a root console"))
        } else {
            console_owner.as_ref().map(|(_, owner, _)| format!("{name} is {owner}'s console"))
        };

        if !human && !in_console {
            if let Some(what) = &what {
                return refuse(format!("{what}, and only the console or a person may {verb} it"));
            }
            if caller.context_id == Some(target_id) || row.performer == Some(caller.actor_id) {
                return refuse(format!(
                    "{name} is this context or one its performer plays, and no performer may {verb} its own context. \
                     To have it done, ask the console, for example: kj drift push console \"please {verb} {name}\""
                ));
            }
        }
        if !human {
            self.require_cap(caller, crate::mcp::Capability::Operator, &format!("context {verb}")).map_err(|denied| {
                KjResult::Err(format!(
                    "{}\nWithout the 'operator' capability a context may not {verb} any context. Ask {}the console.",
                    denied.message(),
                    self.who_answers_for(caller),
                ))
            })?;
        }
        if verb == "conclude" && target_is_root {
            return refuse(format!(
                "{name} is a root console. Conclusion has no undo, and a concluded context \
                 refuses drifts. To start its history fresh, run kj context rotate {name}"
            ));
        }
        if verb != "promote" {
            match &console_owner {
                Some((owner, owner_name, true)) if caller.actor_id != *owner => {
                    return refuse(format!("{name} is {owner_name}'s console, and only {owner_name} may {verb} it"));
                }
                Some((_, owner_name, false)) if !human => {
                    return refuse(format!(
                        "{name} is the console of {owner_name}, who is not a live root, and only a person may {verb} it"
                    ));
                }
                _ => {}
            }
            if !human && target_is_root {
                return refuse(format!("{name} is a root console, and only a person may {verb} it"));
            }
        }
        Ok(())
    }

    /// `kj context conclude <ctx>` — the explicit "this work is done" act.
    ///
    /// Sets `concluded_at` + the `Concluded` lifecycle state (KernelDb first as
    /// the authoritative stamp, then the in-memory drift router so `listContexts`
    /// reflects it immediately). Single context — unlike archive it does NOT
    /// recurse into children. Reversible by forking; idempotent (re-concluding a
    /// concluded context is a no-op success). Authority:
    /// [`Self::require_placement_authority`].
    async fn context_conclude(&self, ctx_ref: &str, caller: &KjCaller) -> KjResult {
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context conclude: {e}")),
            }
        };
        if let Err(denied) = self.require_placement_authority("conclude", target_id, caller) {
            return denied;
        }

        let newly = {
            let db = self.kernel_db().lock();
            match db.conclude_context(target_id) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj context conclude: {e}")),
            }
        };

        // Reflect in the drift router (Live/Staging → Concluded). Harmless if the
        // context was already concluded.
        {
            let mut drift = self.drift_router().write();
            let _ = drift.set_state(target_id, ContextState::Concluded);
        }

        if newly {
            KjResult::ok(format!("concluded {}", target_id.short()))
        } else {
            KjResult::ok(format!("{} already concluded", target_id.short()))
        }
    }

    /// `kj context promote <ctx>` — bring a context into ring 0 ("active").
    /// Not latched; authority as for conclude
    /// ([`Self::require_placement_authority`]). First-write-wins
    /// on the timestamp — re-promoting an already-promoted context is a no-op
    /// success. Promoting an ARCHIVED context (reachable by full id only)
    /// resurrects it — promote is the resurrection door; the archive is
    /// memory to drift back from, not trash. Errors loudly when the active
    /// ring is full ([`crate::kernel_db::ACTIVE_RING_CAPACITY`] seats) —
    /// ring 0 is a hand-curated row, so seats never appear or vanish without
    /// an explicit act.
    async fn context_promote(&self, ctx_ref: &str, caller: &KjCaller) -> KjResult {
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context promote: {e}")),
            }
        };
        if let Err(denied) = self.require_placement_authority("promote", target_id, caller) {
            return denied;
        }

        let outcome = {
            let db = self.kernel_db().lock();
            match db.promote_context(target_id) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj context promote: {e}")),
            }
        };

        match outcome {
            PromoteOutcome::Promoted => KjResult::ok(format!("promoted {}", target_id.short())),
            PromoteOutcome::AlreadyPromoted => {
                KjResult::ok(format!("{} already promoted", target_id.short()))
            }
            PromoteOutcome::Resurrected { concluded } => {
                // Mirror archive's DriftRouter sync in reverse: the router
                // still holds Archived and would keep the context dead to
                // sessions. Conclusion is orthogonal to placement — a
                // resurrected concluded context comes back Concluded.
                let state = if concluded {
                    ContextState::Concluded
                } else {
                    ContextState::Live
                };
                {
                    let mut drift = self.drift_router().write();
                    let _ = drift.set_state(target_id, state);
                }
                KjResult::ok(format!(
                    "resurrected {} from the archive — promoted",
                    target_id.short()
                ))
            }
        }
    }

    /// `kj context demote <ctx>` — push a context outward one step on the
    /// demote ladder (see [`crate::kernel_db::KernelDb::demote_context`]).
    /// Authority as for conclude ([`Self::require_placement_authority`]).
    /// Only the ladder's terminal step (archive) latches without
    /// `--confirm` and touches the drift router.
    async fn context_demote(&self, ctx_ref: &str, caller: &KjCaller) -> KjResult {
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
            }
        };
        if let Err(denied) = self.require_placement_authority("demote", target_id, caller) {
            return denied;
        }

        // The ladder's next step archives an already demoted context. That
        // step latches as `kj context archive` does, and its archive
        // lifecycle runs first, as `kj context archive` runs it.
        let archives = |row: &Option<ContextRow>| {
            matches!(row, Some(row) if row.demoted_at.is_some() && !row.is_archived())
        };
        let latch = || KjResult::Latch {
            command: "kj context demote".to_string(),
            target: ctx_ref.to_string(),
            message: format!(
                "kj context demote {ctx_ref} archives it, because it is already demoted; re-run with --confirm"
            ),
        };
        let archiving = match self.kernel_db().lock().get_context(target_id) {
            Ok(row) => archives(&row),
            Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
        };
        // That step refuses whatever `kj context archive` refuses for every
        // caller, before it latches.
        if archiving && let Err(why) = self.archive_refusal(target_id) {
            return KjResult::Err(format!("kj context demote: {why}"));
        }
        if archiving {
            match self.kernel_db().lock().held_drift_refusal(target_id) {
                Ok(None) => {}
                Ok(Some(why)) => return KjResult::Err(format!("kj context demote: {why}")),
                Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
            }
        }
        if archiving && !caller.confirmed {
            return latch();
        }
        if archiving && let Err(e) = self.run_archive_lifecycle(target_id, caller).await {
            return KjResult::Err(format!("kj context demote: {} stays live: {e}", target_id.short()));
        }

        let (outcome, shadows) = {
            let db = self.kernel_db().lock();
            // Another demote may have landed after the read above. An
            // unconfirmed step latches again; a confirmed one that decided
            // to demote is refused by the write, which takes `archiving`.
            if !caller.confirmed {
                match db.get_context(target_id) {
                    Ok(row) if archives(&row) => return latch(),
                    Ok(_) => {}
                    Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
                }
            }
            match db.demote_context_with_shadows(target_id, archiving, Some(caller.actor_id)) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
            }
        };
        self.archived_in_router(shadows);

        match outcome {
            DemoteOutcome::Unpromoted => KjResult::ok(format!(
                "{} unpromoted (automatic placement)",
                target_id.short()
            )),
            DemoteOutcome::Demoted => KjResult::ok(format!("demoted {}", target_id.short())),
            DemoteOutcome::Archived => {
                self.archived_in_router(std::iter::once(target_id));
                KjResult::ok(format!(
                    "{} demoted past the rim — archived",
                    target_id.short()
                ))
            }
        }
    }

    /// `kj context pause <ctx>` / `resume` — set or clear the "suspend
    /// activity" flag. Design-only: no behavioral gating is wired yet (see
    /// the doc on `ContextRow::paused_at`). Not latched, not
    /// capability-gated. Unlike promote/demote this is a plain on/off flag,
    /// not append-ordered — every call unconditionally overwrites.
    async fn context_pause(&self, ctx_ref: &str, caller: &KjCaller, paused: bool) -> KjResult {
        let verb = if paused { "pause" } else { "resume" };
        let target_id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context {verb}: {e}")),
            }
        };

        {
            let db = self.kernel_db().lock();
            if let Err(e) = db.set_context_paused(target_id, paused) {
                return KjResult::Err(format!("kj context {verb}: {e}"));
            }
        }

        if paused {
            KjResult::ok(format!("paused {}", target_id.short()))
        } else {
            KjResult::ok(format!("resumed {}", target_id.short()))
        }
    }

    /// `kj context rename <name> [--context <ref>]` — set a context's label.
    /// Unlike `kj context retag` below, this is not latched: it renames the
    /// resolved context's own label rather than moving a label between
    /// contexts.
    ///
    /// DB-first (the UNIQUE constraint on `contexts.label` is the uniqueness
    /// authority — `update_label` maps its violation to a typed "already in
    /// use" error), then the drift router's live label index mirrors it. A
    /// mirror failure after a successful persist is reported loudly rather
    /// than swallowed; a kernel restart converges from the DB.
    async fn context_rename(
        &self,
        name: &str,
        ctx_ref: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let id = {
            let db = self.kernel_db().lock();
            match super::refs::resolve_context_arg(ctx_ref, caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context rename: {e}")),
            }
        };

        let old_label = {
            let db = self.kernel_db().lock();
            let old = db
                .get_context(id)
                .ok()
                .flatten()
                .and_then(|row| row.label);
            if let Err(e) = db.update_label(id, Some(name)) {
                return KjResult::Err(format!("kj context rename: {e}"));
            }
            old
        };

        if let Err(e) = self.drift_router().write().rename(id, Some(name)) {
            return KjResult::Err(format!(
                "kj context rename: persisted to DB but the live label index \
                 failed to update ({e}); a kernel restart will converge"
            ));
        }

        let from = old_label.unwrap_or_else(|| id.short());
        KjResult::ok(format!("renamed {from} → '{name}' ({})", id.short()))
    }

    /// `kj context retag <label> <ctx>` — move a label to a different
    /// context. `Destroy`-classed (`kj/effect.rs`); the dispatcher
    /// latches an unconfirmed call before this handler runs.
    async fn context_retag(&self, label: &str, ctx_ref: &str, caller: &KjCaller) -> KjResult {
        // Resolve the new holder and find old holder (single lock scope)
        let (new_holder_id, old_holder) = {
            let db = self.kernel_db().lock();
            let new_holder_id =
                match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj context retag: {e}")),
                };
            let old_holder = db.find_context_by_label(label).ok().flatten();
            (new_holder_id, old_holder)
        };

        // Apply label changes (single lock scope, no await)
        {
            let db = self.kernel_db().lock();
            if let Some(ref old) = old_holder
                && let Err(e) = db.update_label(old.context_id, None)
            {
                return KjResult::Err(format!("kj context retag: failed to clear old label: {e}"));
            }
            if let Err(e) = db.update_label(new_holder_id, Some(label)) {
                return KjResult::Err(format!("kj context retag: {e}"));
            }
        }

        // Update DriftRouter labels (no db lock held)
        let mut drift = self.drift_router().write();
        if let Some(ref old) = old_holder {
            let _ = drift.rename(old.context_id, None);
        }
        let _ = drift.rename(new_holder_id, Some(label));

        KjResult::ok(format!("retagged '{}' → {}", label, new_holder_id.short()))
    }
}

/// Build the iteration payload for `kj context list`: a JSON array of
/// resolver-friendly handles (label when set, else the **full** context_id
/// hex). These are exactly the strings other kj subcommands accept as
/// `<ctx>`, so `for c in $(kj context list); do kj context info $c; done`
/// round-trips. The rule: `.data` carries full ids; text rendering may
/// truncate to a short prefix for readability.
fn context_handles<'a, I>(rows: I) -> serde_json::Value
where
    I: IntoIterator<Item = &'a ContextRow>,
{
    serde_json::Value::Array(
        rows.into_iter()
            .map(|row| {
                let handle = row
                    .label
                    .clone()
                    .unwrap_or_else(|| row.context_id.to_hex());
                serde_json::Value::String(handle)
            })
            .collect(),
    )
}

/// The context a verb argument names, with its row.
pub(super) fn resolve_character_arg(
    arg: Option<&str>,
    caller: &KjCaller,
    db: &KernelDb,
) -> Result<(ContextId, ContextRow), String> {
    let context = super::refs::resolve_context_arg(arg, caller, db)?;
    let row = db.get_context(context).map_err(|e| e.to_string())?.ok_or_else(|| {
        format!("context {} has no row", context.short())
    })?;
    Ok((context, row))
}

/// The context a `--senpai` value names. An empty value refuses: the shared
/// reference resolver would read it as the current context. With
/// `include_archived`, a label or id prefix that matches no live context also
/// searches the archived ones.
fn resolve_senpai_arg(
    arg: &str,
    caller: &KjCaller,
    db: &KernelDb,
    include_archived: bool,
) -> Result<ContextId, String> {
    if arg.is_empty() {
        return Err("--senpai needs a context".to_string());
    }
    let reference = super::refs::parse_context_ref(arg);
    if include_archived {
        super::refs::resolve_context_ref_including_archived(&reference, caller, db)
    } else {
        super::refs::resolve_context_ref(&reference, caller, db)
    }
}

/// `label (short-id), character` of the context; `-` for a context with no performer.
pub(super) fn context_line(db: &KernelDb, row: &ContextRow) -> String {
    format!("{}, {}", db.context_name(row.context_id), row.performer.map_or_else(|| "-".to_string(), |p| db.name_for(p)))
}

pub(super) fn context_json(db: &KernelDb, row: &ContextRow) -> serde_json::Value {
    serde_json::json!({
        "context": row.context_id.to_hex(),
        "label": row.label,
        "character": row.performer.map(|p| db.name_for(p)),
        "character_id": row.performer.map(|p| p.to_hex()),
    })
}

impl KjDispatcher {
    /// `kj context set [<ctx>] --senpai <senpai-ctx>`: every check and the
    /// write run under one lock and one transaction. The judge characters
    /// the council blocks name are read from gate.toml first, to tell a
    /// judge shadow.
    async fn context_set_senpai(&self, context: Option<&str>, senpai: &str, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let moved = (|| -> Result<(ContextRow, ContextRow), String> {
            let (target, _) = resolve_character_arg(context, caller, &db)?;
            let senpai = resolve_senpai_arg(senpai, caller, &db, false)?;
            db.in_transaction(|db| Ok(set_senpai(db, target, senpai, caller)))
                .map_err(|e| e.to_string())?
        })();
        match moved {
            Ok((row, senpai)) => KjResult::ok_with_data(
                format!("{} now answers to {}", context_line(&db, &row), context_line(&db, &senpai)),
                serde_json::json!({ "context": context_json(&db, &row), "senpai": context_json(&db, &senpai) }),
            ),
            Err(e) => KjResult::Err(format!("kj context set --senpai: {e}")),
        }
    }
}

/// How long a rotation waits for the beat scheduler to answer one detach.
/// The scheduler answers a command as it takes it, so a longer wait means
/// it is stuck.
const ROTATION_DETACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A rotation between the insert of its successor and its commit. Every
/// stop before the commit goes through [`Self::abandon`]
/// ([`KjDispatcher::abandon_rotation`]). An attempt dropped while open —
/// its future dropped, or a panic — abandons the rotation too and logs it.
/// [`Self::committed`] closes it after the commit, and [`Self::deferred`]
/// when a running turn's end takes the rotation over.
pub(crate) struct RotationAttempt<'a> {
    kj: &'a KjDispatcher,
    predecessor: ContextId,
    successor: ContextId,
    /// The tracks the predecessor may have left: the abandon attaches it to
    /// them again and to no others.
    left: Vec<String>,
    open: bool,
}

impl<'a> RotationAttempt<'a> {
    fn new(kj: &'a KjDispatcher, predecessor: ContextId, successor: ContextId) -> Self {
        Self { kj, predecessor, successor, left: Vec::new(), open: true }
    }

    /// Abandon the rotation; the text is for the caller's message.
    fn abandon(mut self) -> String {
        self.open = false;
        self.kj.abandon_rotation(self.predecessor, self.successor, &self.left)
    }

    fn committed(mut self) {
        self.open = false;
    }

    fn deferred(mut self) {
        self.open = false;
    }
}

impl Drop for RotationAttempt<'_> {
    fn drop(&mut self) {
        if self.open {
            tracing::error!(
                predecessor = %self.predecessor.short(),
                successor = %self.successor.short(),
                "a rotation stopped before its commit without settling; abandoning it"
            );
            let fate = self.kj.abandon_rotation(self.predecessor, self.successor, &self.left);
            tracing::warn!(predecessor = %self.predecessor.short(), "abandoned rotation: {fate}");
        }
    }
}

impl KjDispatcher {
    /// Delete the copied document of a rotation that stopped before its
    /// successor's rows were written, so no document is left that no
    /// context owns. Returns text for the caller's message, ending in "; ",
    /// when there was a copy.
    fn discard_unowned_document(&self, successor: ContextId) -> String {
        if !self.block_store().contains(successor) {
            return String::new();
        }
        match self.block_store().delete_document(successor) {
            Ok(()) => "deleted the copied conversation; ".to_string(),
            Err(e) => {
                tracing::error!(successor = %successor.short(), "could not delete the copied conversation of a rotation that stopped: {e}");
                format!("could not delete the copied conversation {successor} ({e}); ")
            }
        }
    }

    /// Mark `archived` contexts archived in the drift router, so it agrees
    /// with their rows and frees their labels, and detach them from the beat
    /// scheduler, which holds no archived context on a track.
    pub(crate) fn archived_in_router(&self, archived: impl IntoIterator<Item = ContextId>) {
        let archived: Vec<ContextId> = archived.into_iter().collect();
        for &id in &archived {
            self.kernel().hud().forget(id);
            self.detach_from_scheduler_unacked(id);
        }
        let mut drift = self.drift_router().write();
        for id in archived {
            let _ = drift.set_state(id, ContextState::Archived);
        }
    }

    /// The tracks `context` is bound to, from its persisted attachment rows.
    fn attached_tracks(&self, context: ContextId) -> Result<Vec<String>, String> {
        let rows = self.kernel_db().lock().list_attachments_for_context(context)
            .map_err(|e| format!("could not read {}'s track attachments: {e}", context.short()))?;
        Ok(rows.into_iter().map(|row| row.track_id).collect())
    }

    /// Detach `context` from every track it is attached to in the beat
    /// scheduler and wait for each acknowledgement. A detach keeps the
    /// persisted attachment row, which a successor copied. With no scheduler
    /// wired, nothing is live and nothing is sent. A refused detach, or one
    /// unanswered within [`ROTATION_DETACH_TIMEOUT`], is an error: the caller
    /// must not go on to attach a second context of the same performer.
    /// `left` collects each track the scheduler may have detached the
    /// context from: every track but one it refused.
    async fn detach_from_scheduler(&self, context: ContextId, left: &mut Vec<String>) -> Result<(), String> {
        for track in self.attached_tracks(context)? {
            let track_id = kaijutsu_types::TrackId::new(track.clone())
                .map_err(|e| format!("track '{track}' of {} is not a valid track id: {e}", context.short()))?;
            let command = crate::hyoushigi::BeatCommand::Detach { track: track_id, context_id: context };
            let Some(reply) = self.kernel().send_beat_request(command) else { return Ok(()) };
            left.push(track.clone());
            match tokio::time::timeout(ROTATION_DETACH_TIMEOUT, reply).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(reason))) => {
                    left.pop();
                    return Err(format!("the beat scheduler refused to detach {} from track '{track}': {reason}", context.short()));
                }
                Ok(Err(_)) => return Err(format!("the beat scheduler dropped the detach of {} from track '{track}'", context.short())),
                Err(_) => return Err(format!(
                    "the beat scheduler did not answer the detach of {} from track '{track}' within {} s",
                    context.short(),
                    ROTATION_DETACH_TIMEOUT.as_secs()
                )),
            }
        }
        Ok(())
    }

    /// The archive paths' detach: fire and forget, in order with any later
    /// attach through the same ingress. A failure to read the rows is logged,
    /// because the archive has already committed.
    fn detach_from_scheduler_unacked(&self, context: ContextId) {
        let tracks = match self.attached_tracks(context) {
            Ok(tracks) => tracks,
            Err(e) => {
                tracing::error!(context = %context.short(), "archived context may stay on its track in the beat scheduler: {e}");
                return;
            }
        };
        for track in tracks {
            match kaijutsu_types::TrackId::new(track.clone()) {
                Ok(track_id) => {
                    self.kernel().send_beat_command(crate::hyoushigi::BeatCommand::Detach { track: track_id, context_id: context });
                }
                Err(e) => tracing::error!(context = %context.short(), track, "persisted attachment names an invalid track id: {e}"),
            }
        }
    }

    /// Delete persisted track attachment rows for archived contexts after
    /// their detach commands have been queued. Failures are logged because the
    /// rotation commit has already landed.
    fn delete_persisted_attachments(&self, contexts: impl IntoIterator<Item = ContextId>) {
        let db = self.kernel_db().lock();
        for context in contexts {
            match db.list_attachments_for_context(context) {
                Ok(rows) => {
                    for row in rows {
                        if let Err(e) = db.delete_attachment(&row.track_id, context) {
                            tracing::error!(
                                context = %context.short(),
                                track = %row.track_id,
                                "failed to delete archived context's persisted attachment: {e}"
                            );
                        }
                    }
                }
                Err(e) => tracing::error!(
                    context = %context.short(),
                    "failed to list archived context's persisted attachments for cleanup: {e}"
                ),
            }
        }
    }

    /// Attach `context` to every track its persisted attachment rows name,
    /// with each track's policy, and play a track whose row says it plays.
    /// A rotation attaches its successor this way after the predecessor's
    /// detach, and an abandoned rotation its predecessor after the
    /// successor's detach; the beat ingress keeps them in that order. `only`
    /// limits the attach to the tracks it names.
    fn attach_from_rows(&self, context: ContextId, only: Option<&[String]>) {
        let entries: Vec<_> = {
            let db = self.kernel_db().lock();
            let rows = match db.list_attachments_for_context(context) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!(
                        context = %context.short(),
                        "could not read the track attachments to attach in the beat scheduler: {e}"
                    );
                    return;
                }
            };
            rows.into_iter()
                .filter(|row| only.is_none_or(|tracks| tracks.contains(&row.track_id)))
                .map(|row| {
                    let (policy, was_playing) = match db.get_track(&row.track_id) {
                        Ok(Some(t)) => (
                            crate::hyoushigi::BeatPolicy {
                                period: std::time::Duration::from_millis(t.period_ms),
                                beats_per_phrase: t.beats_per_phrase,
                            },
                            t.playing,
                        ),
                        Ok(None) => (crate::hyoushigi::BeatPolicy::musician_default(), false),
                        Err(e) => {
                            tracing::warn!(
                                context = %context.short(),
                                track = %row.track_id,
                                "could not read the track policy to attach in the beat scheduler; using default: {e}"
                            );
                            (crate::hyoushigi::BeatPolicy::musician_default(), false)
                        }
                    };
                    (row, policy, was_playing)
                })
                .collect()
        };

        for (row, policy, was_playing) in entries {
            let track = match kaijutsu_types::TrackId::new(row.track_id.clone()) {
                Ok(track) => track,
                Err(e) => {
                    tracing::error!(
                        context = %context.short(),
                        track = %row.track_id,
                        "persisted attachment names an invalid track id: {e}"
                    );
                    continue;
                }
            };
            let attachment = crate::hyoushigi::Attachment {
                wakeup: crate::hyoushigi::Cadence::new(row.wakeup_every),
                rotate: row.rotate_every_phrases.map(crate::hyoushigi::Cadence::new),
                ooda_armed: row.ooda_armed,
                pulse: 0,
            };
            self.kernel().send_beat_command(crate::hyoushigi::BeatCommand::Attach {
                track: track.clone(),
                context_id: context,
                attachment,
                policy,
            });
            if was_playing {
                self.kernel().send_beat_command(crate::hyoushigi::BeatCommand::Play(track));
            }
        }
    }
}

/// The checks and the write behind `kj context set --senpai`, inside the caller's
/// transaction. The inner `Err` is the refusal.
fn set_senpai(
    db: &KernelDb,
    target: ContextId,
    senpai: ContextId,
    caller: &KjCaller,
) -> Result<(ContextRow, ContextRow), String> {
    let row = db.get_context(target).map_err(|e| e.to_string())?
        .ok_or_else(|| format!("context {} has no row", target.short()))?;
    if db.is_root_console(target).map_err(|e| e.to_string())? {
        return Err(format!(
            "{} is a root console, the top of its lineage, and has no senpai to move to; `kj context rotate` replaces it",
            db.context_name(target)
        ));
    }
    if let Some(kind) = db.shadow_kind(&row).map_err(|e| e.to_string())? {
        return Err(format!(
            "{} is a {kind} shadow, which answers to the context it shadows; archive it with that context instead",
            db.context_name(target)
        ));
    }
    let senpai_row = db.get_context(senpai).map_err(|e| e.to_string())?
        .ok_or_else(|| format!("senpai {} has no row", senpai.short()))?;
    db.context_authority(target, caller.actor_id, GovernedAct::Move).map_err(|e| e.to_string())??;
    db.may_place_under(senpai, caller.actor_id).map_err(|e| e.to_string())??;
    if senpai_row.is_archived() {
        return Err(format!(
            "{} is archived; a context answers to a live senpai, or `kj context promote` it first",
            db.context_name(senpai)
        ));
    }
    // The holder is the senpai's performer, or the nearest performer above it.
    let holder = match senpai_row.performer {
        Some(performer) => Some(performer),
        None => db.senpai_holder(senpai).map_err(|e| e.to_string())?.map(|(_, performer)| performer),
    };
    let live = match holder {
        Some(holder) => db.get_character(holder).map_err(|e| e.to_string())?.is_some_and(|c| c.retired_at.is_none()),
        None => false,
    };
    if !live {
        return Err(format!(
            "{} has no live holder: its character is retired or it has none, so nobody would answer for {}",
            db.context_name(senpai), db.context_name(target)
        ));
    }
    // An ask raised in the moved context, or in a context below it, may
    // climb through it, so it blocks the move.
    let mut below = vec![target];
    let mut next = 0;
    while next < below.len() {
        for kohai in db.kohai_of(below[next]).map_err(|e| e.to_string())? {
            if !below.contains(&kohai) {
                below.push(kohai);
            }
        }
        next += 1;
    }
    let pending = db.list_unresolved_asks().map_err(|e| e.to_string())?;
    if pending.iter().any(|ask| below.iter().any(|c| ask.context_id.as_slice() == c.as_bytes())) {
        return Err(format!("settle or cancel the pending asks of {} before moving it", db.context_name(target)));
    }
    db.set_context_senpai(target, Some(senpai)).map_err(|e| e.to_string())?;
    let moved = db.get_context(target).map_err(|e| e.to_string())?.unwrap_or(row);
    Ok((moved, senpai_row))
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for ContextArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for ContextConfigArgs {
    fn effect(&self) -> Effect {
        // Only ever flattened into `create`/`set`, both of which write.
        Effect::Write
    }
}

impl Classify for ContextCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::List { .. }
            | Self::Info { .. }
            | Self::Turns { .. }
            | Self::Prompt { .. }
            | Self::Current
            | Self::Log { .. } => Effect::Read,
            Self::Create { .. }
            | Self::Switch { .. }
            | Self::Scratch
            | Self::Rebind { .. }
            | Self::Rotate { .. }
            | Self::Set { .. }
            | Self::Unset { .. }
            | Self::Rename { .. }
            | Self::Conclude { .. }
            | Self::Promote { .. }
            | Self::Demote { .. }
            | Self::Pause { .. }
            | Self::Resume { .. }
            | Self::Hydrate { .. } => Effect::Write,
            Self::Archive { .. } | Self::Retag { .. } => Effect::Destroy,
            Self::Control(command) => command.effect(),
        }
    }
}

/// Provider-billed tool uses as `web_search 3, web_extractor 1`.
pub(super) fn describe_tool_uses(uses: &[(String, i64)]) -> String {
    uses.iter().map(|(tool, calls)| format!("{tool} {calls}")).collect::<Vec<_>>().join(", ")
}

/// Provider-billed tool uses as a JSON object of tool name to call count.
pub(super) fn tool_uses_json(uses: &[(String, i64)]) -> serde_json::Value {
    serde_json::Value::Object(uses.iter().map(|(tool, calls)| (tool.clone(), serde_json::json!(calls))).collect())
}

/// How `kj context info` writes a context's cost. Calls with no price are
/// said plainly: the amount is then a floor, or wholly unknown.
pub(super) fn describe_cost(cost: &crate::pricing::ContextCost) -> String {
    let priced = |n: u64| if n == 1 { "1 call priced".to_string() } else { format!("{n} calls priced") };
    // Counts model calls and provider-billed tool uses alike.
    let unpriced = |n: u64| if n == 1 { "1 call has no price".to_string() } else { format!("{n} calls have no price") };
    let amount = kaijutsu_types::format_micro_dollars(cost.micros);
    match (cost.priced_calls, cost.unpriced_calls) {
        (_, 0) => format!("{amount} ({})", priced(cost.priced_calls)),
        (0, n) => format!(
            "unknown ({}: `kj price set <backend>/<model> --input <$/M> --output <$/M>`, \
             or `kj price set-tool <backend> <tool> --per-call <$>`)",
            unpriced(n)
        ),
        (_, n) => format!("at least {amount} ({}, {}: `kj price list`)", priced(cost.priced_calls), unpriced(n)),
    }
}

/// How many recent turns `kj context rotate --compact` carries by default.
const DEFAULT_ROTATE_KEEP: usize = 6;

/// What `kj context rotate --compact` chose from one version of a
/// predecessor's blocks.
struct CompactSelection {
    /// History-eligible blocks before the carried turns, for the summary.
    earlier: Vec<kaijutsu_types::BlockSnapshot>,
    /// The user and model text of the carried turns.
    carried: std::collections::HashSet<BlockId>,
    /// How many turns the carried text comes from.
    turns: usize,
    /// The blocks of those turns that are not carried.
    left_out: Vec<kaijutsu_types::BlockSnapshot>,
}

/// What a compact rotation put in the successor, for its note.
struct CompactCarry {
    turns: usize,
    summarized: bool,
    /// How many of the oldest earlier turn groups the summary's input bound
    /// left out.
    omitted_turns: usize,
    instruction_path: Option<String>,
    left_out: Vec<kaijutsu_types::BlockSnapshot>,
}

/// Pick the last `keep` turns of `blocks`, the text of them to carry and
/// everything eligible before them to summarize.
///
/// A turn is a turn group whose first history-eligible block is user text,
/// so the carried text always opens on the person's words. A group led by
/// anything else, such as an earlier summary or a person's shell command,
/// counts as no turn: before the first kept turn it is summarized, and
/// after it its text is carried with the turn it follows.
fn select_compact_tail(blocks: &[kaijutsu_types::BlockSnapshot], keep: usize) -> CompactSelection {
    use kaijutsu_types::{BlockKind, Role};
    use crate::llm::hydrate::is_history_eligible;
    let ranges = crate::drift::closed_eligible_turn_ranges(blocks);
    let is_turn = |range: &std::ops::Range<usize>| {
        blocks[range.clone()]
            .iter()
            .find(|b| is_history_eligible(b))
            .is_some_and(|b| b.role == Role::User && b.kind == BlockKind::Text)
    };
    let mut turns = 0;
    let mut cut = blocks.len();
    for range in ranges.iter().rev() {
        if turns == keep {
            break;
        }
        if is_turn(range) {
            turns += 1;
            cut = range.start;
        }
    }
    let earlier = blocks[..cut].iter().filter(|b| is_history_eligible(b)).cloned().collect();
    let mut carried = std::collections::HashSet::new();
    let mut left_out = Vec::new();
    for block in &blocks[cut..] {
        if is_history_eligible(block) && block.kind == BlockKind::Text && matches!(block.role, Role::User | Role::Model) {
            carried.insert(block.id);
        } else if is_history_eligible(block) || block.kind == BlockKind::File {
            left_out.push(block.clone());
        }
    }
    CompactSelection { earlier, carried, turns, left_out }
}

fn count_phrase(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The note a compact rotation leaves in the successor.
fn compaction_note(name: &str, predecessor: &str, carry: &CompactCarry) -> String {
    use kaijutsu_types::BlockKind;
    let turns = count_phrase(carry.turns, "turn", "turns");
    let mut note = if carry.summarized {
        format!("Rotated from '{name}' ({predecessor}) with a summary of the earlier conversation and its last {turns} (text only).")
    } else {
        format!("Rotated from '{name}' ({predecessor}) with its last {turns} (text only).")
    };
    if let Some(path) = &carry.instruction_path {
        note.push_str(&format!(" Instruction: {path}."));
    }
    if carry.omitted_turns > 0 {
        note.push_str(&format!(
            " The summary left out the oldest {}, which did not fit KJ_DISTILL_INPUT_BYTES.",
            count_phrase(carry.omitted_turns, "turn", "turns"),
        ));
    }
    note.push_str(" The predecessor's system instructions stayed behind; this context's create lifecycle wrote fresh ones.");
    let mut kinds: Vec<(&str, &str, usize)> = vec![
        ("tool call", "tool calls", 0),
        ("tool result", "tool results", 0),
        ("thinking block", "thinking blocks", 0),
        ("notification", "notifications", 0),
        ("drift block", "drift blocks", 0),
        ("error", "errors", 0),
        ("file", "files", 0),
        ("other block", "other blocks", 0),
    ];
    for block in &carry.left_out {
        let slot = match block.kind {
            BlockKind::ToolCall => 0,
            BlockKind::ToolResult => 1,
            BlockKind::Thinking => 2,
            BlockKind::Notification => 3,
            BlockKind::Drift => 4,
            BlockKind::Error => 5,
            BlockKind::File => 6,
            _ => 7,
        };
        kinds[slot].2 += 1;
    }
    let left: Vec<String> = kinds.iter().filter(|k| k.2 > 0).map(|(one, many, n)| count_phrase(*n, one, many)).collect();
    if !left.is_empty() {
        note.push_str(&format!(" Left out of those turns: {}.", left.join(", ")));
    }
    let mut files: Vec<String> = Vec::new();
    for block in &carry.left_out {
        let path = match block.kind {
            BlockKind::File => block.file_path.clone(),
            BlockKind::ToolCall => block
                .tool_input
                .as_deref()
                .and_then(|input| serde_json::from_str::<serde_json::Value>(input).ok())
                .and_then(|input| input.get("path").and_then(|p| p.as_str()).map(str::to_string)),
            _ => None,
        };
        if let Some(path) = path
            && !files.contains(&path)
        {
            files.push(path);
        }
    }
    if !files.is_empty() {
        note.push_str(&format!(" Files those turns named, without their content: {}.", files.join(", ")));
    }
    note
}

#[cfg(test)]
mod tests {
    use super::{insert_new_context_checked, ContextConfig, EgressAssignment, CharacterPlacement};
    use crate::kj::KjResult;
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{ContextId, ContextState, PrincipalId};

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn context_list_empty() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("context"), s("list")], &c).await;
        assert!(result.is_ok());
        assert_eq!(result.message(), "(no contexts)");
    }

    #[tokio::test]
    async fn context_list_shows_contexts() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("default"), None, principal);
        let _ = register_context(&d, Some("alt"), None, principal);

        let c = caller_with_context(ctx_id);
        let result = d.dispatch(&[s("context"), s("list")], &c).await;
        assert!(result.is_ok());
        let msg = result.message();
        assert!(msg.contains("default"), "output: {msg}");
        assert!(msg.contains("alt"), "output: {msg}");
        // Current context should be marked
        assert!(msg.contains("*"), "output: {msg}");
    }

    #[tokio::test]
    async fn context_list_tree() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let root = register_context(&d, Some("root"), None, principal);

        let _child = register_context(&d, Some("child"), Some(root), principal);

        let c = caller_with_context(root);
        let result = d
            .dispatch(&[s("context"), s("list"), s("--tree")], &c)
            .await;
        assert!(result.is_ok());
        let msg = result.message();
        assert!(msg.contains("root"), "output: {msg}");
        assert!(msg.contains("child"), "output: {msg}");
    }

    /// A context created after a sibling that already has children lists
    /// after that sibling's whole subtree, so every child sits under its
    /// real parent.
    #[tokio::test]
    async fn context_list_tree_keeps_children_under_their_parent() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(3));
        let root = register_context(&d, Some("amy"), None, principal);
        pause().await;
        let parent = register_context(&d, Some("parent"), Some(root), principal);
        pause().await;
        let _kid_a = register_context(&d, Some("kid-a"), Some(parent), principal);
        pause().await;
        let _kid_b = register_context(&d, Some("kid-b"), Some(parent), principal);
        pause().await;
        let newcomer = register_context(&d, Some("newcomer"), Some(root), principal);

        let result = d
            .dispatch(&[s("context"), s("list"), s("--tree")], &caller_with_context(newcomer))
            .await;
        assert!(result.is_ok(), "{}", result.message());
        let lines: Vec<(usize, &str)> = result
            .message()
            .lines()
            .map(|l| (l.find("└─").map_or(0, |at| at), l))
            .collect();
        let labels: Vec<&str> = lines
            .iter()
            .map(|(_, l)| ["newcomer", "kid-a", "kid-b", "parent", "amy"].into_iter().find(|n| l.contains(n)).unwrap())
            .collect();
        assert_eq!(labels, ["amy", "parent", "kid-a", "kid-b", "newcomer"], "{}", result.message());
        let indent = |label: &str| lines[labels.iter().position(|l| *l == label).unwrap()].0;
        assert!(indent("kid-a") > indent("parent"), "{}", result.message());
        assert_eq!(indent("kid-a"), indent("kid-b"), "{}", result.message());
        assert_eq!(indent("newcomer"), indent("parent"), "{}", result.message());
        assert!(lines[4].1.starts_with('*'), "the caller's row is marked: {}", result.message());
    }

    /// `kj context show` is `kj context info`, so it takes a context like
    /// `kj character show` does, and `current` still prints the current one.
    #[tokio::test]
    async fn context_show_is_info_and_current_still_prints_the_current_context() {
        let d = test_dispatcher().await;
        let ctx_id = register_context(&d, Some("showme"), None, PrincipalId::new());
        let c = caller_with_context(ctx_id);
        let shown = d.dispatch(&[s("context"), s("show"), s(".")], &c).await;
        assert!(shown.is_ok(), "{}", shown.message());
        let info = d.dispatch(&[s("context"), s("info"), s(".")], &c).await;
        assert_eq!(shown.message(), info.message());
        let KjResult::Ok { data: Some(data), .. } = &shown else { panic!("show carries the info record: {shown:?}") };
        assert_eq!(data["context_id"], ctx_id.to_hex());
        let by_label = d.dispatch(&[s("context"), s("show"), s("showme")], &c).await;
        assert!(by_label.is_ok(), "{}", by_label.message());
        let current = d.dispatch(&[s("context"), s("current")], &c).await;
        assert!(current.is_ok(), "{}", current.message());
        assert!(current.message().contains("showme"), "{}", current.message());
        assert!(!current.message().contains("Created:"), "`current` is not the info text: {}", current.message());
    }

    #[tokio::test]
    async fn context_info_current() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_id = register_context(&d, Some("myctx"), None, principal);
        // `register_context` writes the rows only; a resident document is
        // what carries a version.
        d.blocks
            .create_document(ctx_id, crate::block_store::DocumentKind::Conversation, None)
            .unwrap();

        let c = caller_with_context(ctx_id);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok());
        let msg = result.message();
        assert!(msg.contains("myctx *"), "output: {msg}");
        assert!(msg.contains("\nVersion: "), "the hydration anchor is shown: {msg}");
        let KjResult::Ok { data: Some(data), .. } = &result else {
            panic!("info carries a record: {result:?}");
        };
        assert!(data["version"].is_u64(), "version rides the record: {data}");
    }

    #[tokio::test]
    async fn context_scratch_creates_then_idempotent() {
        // M5-F7: `kj context scratch` creates the well-known "scratch"
        // context the first time and is a read on subsequent calls.
        let d = test_dispatcher().await;
        let c = test_caller();
        let (_, console) = d.kernel_db().lock().seed_test_root_console().unwrap();

        let first = d.dispatch(&[s("context"), s("scratch")], &c).await;
        assert!(first.is_ok(), "first call failed: {}", first.message());
        assert!(
            first.message().contains("created scratch"),
            "first call should report creation, got: {}",
            first.message()
        );

        // Second call must not re-create — db.resolve_context("scratch")
        // returns the existing id.
        let second = d.dispatch(&[s("context"), s("scratch")], &c).await;
        assert!(second.is_ok(), "second call failed: {}", second.message());
        assert!(
            second.message().contains("scratch context exists"),
            "second call should report existing, got: {}",
            second.message()
        );
        let scratch = d.kernel_db().lock().find_context_by_label("scratch").unwrap().unwrap();
        assert_eq!(d.kernel_db().lock().senpai_of(scratch.context_id).unwrap(), Some(console), "scratch answers to the only live root's console");
    }

    #[tokio::test]
    async fn context_switch_by_label() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx_a = register_context(&d, Some("alpha"), None, principal);
        let _ctx_b = register_context(&d, Some("beta"), None, principal);

        let c = caller_with_context(ctx_a);
        let result = d
            .dispatch(&[s("context"), s("switch"), s("beta")], &c)
            .await;
        match &result {
            KjResult::Switch(id, msg) => {
                assert!(msg.contains("switched to beta"), "msg: {msg}");
                assert_ne!(*id, ctx_a);
            }
            other => panic!("expected Switch, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn context_switch_already_current() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("only"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(&[s("context"), s("switch"), s("only")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("already"));
    }

    #[tokio::test]
    async fn the_senpai_holder_can_change_the_egress_list_when_the_lineage_root_is_retired() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (coder, "coder")] {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id,
                    name: name.into(),
                    created_at: 0,
                    retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
        }
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("explicit-reviewer"), coder);
        {
            let db = d.kernel_db().lock();
            db.assign_test_review(context, Some(coder), Some(lead)).unwrap();
            db.conn_for_ledger().execute(
                "UPDATE characters SET retired_at = 1 WHERE principal_id = ?1",
                [amy.as_bytes().as_slice()],
            ).unwrap();
        }
        let lead_caller = crate::kj::KjCaller {
            principal_id: lead,
            actor_id: lead,
            reviewer_id: None,
            context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(),
            confirmed: false,
            rc_depth: 0,
            privileged: false,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let assign = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &lead_caller).await;
        assert!(assign.is_ok(), "{}", assign.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);
    }

    /// The hard cut: the reviewer override and the director column have no
    /// flags left on `kj context set`.
    #[tokio::test]
    async fn context_set_has_no_routing_override_flags() {
        let d = test_dispatcher().await;
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("no-overrides"), test_reviewer_principal());
        let caller = crate::kj::test_helpers::caller_with_context(context);
        for flag in [vec![s("--reviewer"), s("amy")], vec![s("--clear-reviewer")], vec![s("--director"), s("amy")]] {
            let mut argv = vec![s("context"), s("set"), s(".")];
            argv.extend(flag.clone());
            let result = d.dispatch(&argv, &caller).await;
            assert!(!result.is_ok(), "{flag:?}");
            assert!(result.message().contains("unexpected argument"), "{flag:?}: {}", result.message());
        }
    }

    /// A context with no performer (a hub, a handoff log) routes its asks to
    /// the holder of its senpai; `kj context info` shows that reviewer, not an error.
    #[tokio::test]
    async fn context_info_shows_the_reviewer_of_a_context_with_no_performer() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let root = crate::kj::test_helpers::register_root_context(&d);
        let bare = register_context(&d, Some("no-performer"), Some(root), amy);
        d.kernel_db().lock().set_context_senpai(bare, Some(root)).unwrap();
        assert_eq!(d.kernel_db().lock().get_context(bare).unwrap().unwrap().performer, None, "precondition");
        let caller = crate::kj::test_helpers::caller_with_context(bare);

        let result = d.dispatch(&[s("context"), s("info"), s(".")], &caller).await;

        assert!(result.is_ok(), "{}", result.message());
        assert!(!result.message().contains("Reviewer error"), "{}", result.message());
        assert!(result.message().contains("Reviewer: amy (senpai)"), "{}", result.message());
        let KjResult::Ok { data: Some(data), .. } = result else { panic!("context info has data") };
        assert_eq!(data["reviewer_name"], "amy");
        assert_eq!(data["reviewer_error"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn context_info_keeps_metadata_when_the_senpai_holder_is_retired() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let retired = PrincipalId::new();
        let context = register_context(&d, Some("broken-review"), None, owner);
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None, principal_id: retired, name: "retired".into(), created_at: 0, retired_at: Some(1), handoff_ctx: None, root_ctx: None, root: false }).unwrap();
            db.assign_test_review(context, Some(owner), Some(retired)).unwrap();
        }
        let caller = crate::kj::KjCaller { principal_id: owner, actor_id: owner, reviewer_id: None, context_id: Some(context), session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: false, cancel: tokio_util::sync::CancellationToken::new() };
        let result = d.dispatch(&[s("context"), s("info"), s(".")], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("Reviewer error:"));
        let KjResult::Ok { data: Some(data), .. } = result else { panic!("context info has data") };
        assert_eq!(data["reviewer_id"], serde_json::Value::Null);
        assert!(data["reviewer_error"].as_str().unwrap().contains("retired"));
        assert_eq!(data["performer"], owner.to_hex());
    }

    /// A context's own model-played performer cannot widen its egress list; its
    /// effective reviewer and lineage root both can.
    #[tokio::test]
    async fn context_set_egress_allow_requires_the_one_authority_rule() {
        let d = test_dispatcher().await;
        let amy_id = test_reviewer_principal();
        let amy = crate::kj::KjCaller {
            principal_id: amy_id,
            actor_id: amy_id,
            reviewer_id: None,
            context_id: None,
            session_id: kaijutsu_types::SessionId::new(),
            confirmed: false,
            rc_depth: 0,
            privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let coder = PrincipalId::new();
        let lead = PrincipalId::new();
        for (principal_id, name) in [(coder, "coder"), (lead, "lead")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-authority"), coder);
        let amy = crate::kj::KjCaller { context_id: Some(context), ..amy };
        d.kernel_db().lock().assign_test_review(context, Some(coder), Some(lead)).unwrap();

        // The played-by character cannot widen its own egress list.
        let coder_call = amy.clone().with_actor(coder, Some(lead));
        let refused = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &coder_call).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("may change its egress list"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_context_egress(context).unwrap().is_empty());

        // The context's effective reviewer (lead) may.
        let lead_call = amy.clone().with_actor(lead, None);
        let allowed = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &lead_call).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);

        // The lineage root (amy) may too.
        let allowed = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("example.org")], &amy).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        assert_eq!(
            d.kernel_db().lock().list_context_egress(context).unwrap(),
            vec!["crates.io".to_string(), "example.org".to_string()],
        );
    }

    /// The holder of a context's senpai may widen its egress list.
    #[tokio::test]
    async fn context_set_egress_allow_is_permitted_for_the_senpai_holder() {
        let d = test_dispatcher().await;
        let amy_id = test_reviewer_principal();
        let director = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: director, name: "banto".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-directed"), amy_id);
        d.kernel_db().lock().assign_test_review(context, None, Some(director)).unwrap();
        let director_caller = crate::kj::KjCaller {
            principal_id: director, actor_id: director, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let result = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &director_caller).await;
        assert!(result.is_ok(), "{}", result.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);
    }

    /// Mirrors `final_assignment_rejects_reviewer_revoked_after_precheck`:
    /// `apply_context_config`'s transaction re-checks the egress authority
    /// under its own lock rather than trusting the precheck, so a revoke
    /// racing the write is refused instead of landing.
    #[tokio::test]
    async fn final_egress_assignment_rejects_authority_revoked_after_precheck() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        let root = crate::kj::test_helpers::register_root_context(&d);
        let context = register_context(&d, Some("stale-egress-reviewer"), Some(root), amy);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (coder, "coder")] {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None, principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false }).unwrap();
            }
            db.assign_test_review(context, Some(coder), Some(lead)).unwrap();
        }
        let expected = d.kernel().resolve_context_review(context).await.unwrap();
        assert_eq!(expected.reviewer.principal_id, lead);
        d.kernel_db().lock().set_context_senpai(context, Some(root)).unwrap();
        let cfg = ContextConfig {
            egress: Some(EgressAssignment {
                allow: vec!["crates.io".to_string()],
                deny: vec![],
                caller_actor: lead,
            }),
            ..Default::default()
        };
        let error = d.apply_context_config(context, &cfg).await.unwrap_err();
        assert!(error.contains("authority changed"), "{error}");
        assert!(d.kernel_db().lock().list_context_egress(context).unwrap().is_empty());
    }

    /// A seat performed by banto, and its judge shadow performed by the judge
    /// character, whose model is on a council backend with
    /// `judge_max_tokens`. Returns the dispatcher, the seat and the shadow.
    async fn judge_shadow_fixture(judge_max_tokens: Option<i64>) -> (crate::kj::KjDispatcher, ContextId, ContextId) {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let banto = PrincipalId::new();
        let judge = PrincipalId::new();
        let db = d.kernel_db().lock();
        for (principal_id, name, dir) in [(banto, "banto", "banto"), (judge, "judge", "judge")] {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: s(name), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        db.seed_test_slots(banto, "mock", "mock-banto", &["model"]).unwrap();
        let nagaya = db.upsert_backend(&crate::kernel_db::BackendRow {
            backend_id: kaijutsu_types::BackendId::new(), name: s("nagaya"), kind: s("council"),
            base_url: Some(s("http://nagaya:8091")), api_key_env: None, api_key_file: None, key_optional: true,
            request_timeout_secs: None, idle_timeout_secs: None, max_concurrent: None, created_at: 0,
            created_by: PrincipalId::system(),
        }).unwrap();
        db.set_character_model(&crate::kernel_db::CharacterModelRow {
            principal_id: judge, backend_id: nagaya.backend_id, model: s("judge-model"),
            max_tokens: judge_max_tokens, temperature: None, top_p: None, effort: None,
            thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, replay_phase: None,
        }).unwrap();
        drop(db);
        let seat = crate::kj::test_helpers::register_rooted_context(&d, Some("banto-seat"), banto);
        let shadow = register_context(&d, Some("judge-banto-seat"), Some(seat), amy);
        let db = d.kernel_db().lock();
        db.update_performer(seat, Some(banto)).unwrap();
        db.write_context_character(shadow, judge, Some(seat), None).unwrap();
        db.mark_judge_shadow(shadow).unwrap();
        drop(db);
        (d, seat, shadow)
    }

    /// Corrupt every `model` slot: no `max_tokens`, which the write path
    /// refuses for a chat model.
    fn clear_model_max_tokens(d: &crate::kj::KjDispatcher) {
        let mut db = d.kernel_db().lock();
        let conn = db.conn_for_test_mut();
        conn.execute_batch("DROP TRIGGER context_slots_never_changed_u").unwrap();
        conn.execute("UPDATE context_slots SET max_tokens = NULL WHERE role = 'model'", []).unwrap();
    }

    /// A judge shadow's `model` slot names a council server with no `max_tokens`
    /// (it runs no chat turns, which is valid and shown by `list`/`log`/`info`).
    #[tokio::test]
    async fn a_judge_shadow_with_a_council_slot_and_no_max_tokens_lists() {
        let (d, seat, shadow) = judge_shadow_fixture(None).await;
        {
            let db = d.kernel_db().lock();
            assert!(db.context_slot(shadow, "model").unwrap().unwrap().max_tokens.is_none());
            match crate::model_resolution::context_model(&db, shadow).unwrap() {
                crate::model_resolution::ContextModelLookup::None(none) => {
                    assert!(none.line().contains("has no max_tokens") && none.line().contains("--max-tokens"), "{}", none.line());
                }
                other => panic!("a judge shadow runs no chat model: {other:?}"),
            }
        }
        let caller = test_caller();
        for argv in [vec![s("context"), s("list")], vec![s("context"), s("list"), s("--tree")]] {
            let r = d.dispatch(&argv, &caller).await;
            assert!(r.is_ok(), "{argv:?}: {}", r.message());
            assert!(r.message().contains("judge-banto-seat"), "{}", r.message());
        }
        let r = d.dispatch(&[s("context"), s("log"), shadow.to_hex()], &caller).await;
        assert!(r.is_ok(), "{}", r.message());
        let r = d.dispatch(&[s("context"), s("info"), shadow.to_hex()], &caller).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(r.message().contains("has no max_tokens"), "{}", r.message());
        let r = d.dispatch(&[s("context"), s("info"), seat.to_hex()], &caller).await;
        assert!(r.is_ok(), "{}", r.message());
    }

    /// A character's model on a council server with `max_tokens` runs chat turns.
    #[tokio::test]
    async fn a_council_model_with_max_tokens_is_a_chat_model() {
        let (d, _seat, shadow) = judge_shadow_fixture(Some(2048)).await;
        let db = d.kernel_db().lock();
        match crate::model_resolution::context_model(&db, shadow).unwrap() {
            crate::model_resolution::ContextModelLookup::Model(m) => {
                assert_eq!((m.backend.as_str(), m.model.as_str(), m.max_tokens), ("nagaya", "judge-model", Some(2048)));
            }
            other => panic!("a council model with max_tokens runs chat turns: {other:?}"),
        }
    }

    /// A council server is exempt only by its backend's kind: a `model` slot
    /// on a chat backend with no `max_tokens` is still corrupt.
    #[tokio::test]
    async fn a_chat_slot_with_no_max_tokens_is_still_corrupt() {
        let (d, seat, _shadow) = judge_shadow_fixture(None).await;
        clear_model_max_tokens(&d);
        let db = d.kernel_db().lock();
        let err = crate::model_resolution::context_model(&db, seat).unwrap_err();
        assert!(err.to_string().contains("no max_tokens"), "{err}");
    }

    /// One context whose model cannot be read does not stop the listing: its
    /// row says so, naming the error, and the others list.
    #[tokio::test]
    async fn a_listing_shows_one_unreadable_model_and_lists_the_rest() {
        let (d, seat, _shadow) = judge_shadow_fixture(None).await;
        clear_model_max_tokens(&d);
        let r = d.dispatch(&[s("context"), s("list")], &test_caller()).await;
        assert!(r.is_ok(), "{}", r.message());
        assert!(r.message().contains("banto-seat"), "{}", r.message());
        assert!(r.message().contains("judge-banto-seat"), "{}", r.message());
        assert!(r.message().contains("unreadable"), "{}", r.message());
        assert!(r.message().contains("no max_tokens"), "{}", r.message());
        let _ = seat;
    }

    /// Fixture for the authority rule: amy's console → banto's seat → a lane
    /// played by coder and a sibling lane played by sibling. Returns the
    /// lane and a caller factory (Operator, in the lane).
    fn authority_fixture(d: &crate::kj::KjDispatcher) -> (ContextId, [PrincipalId; 4], impl Fn(PrincipalId) -> crate::kj::KjCaller) {
        let amy = test_reviewer_principal();
        let [banto, coder, sibling] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        for (principal_id, name) in [(banto, "banto"), (coder, "coder"), (sibling, "sibling"), (PrincipalId::new(), "judge")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let seat = crate::kj::test_helpers::register_rooted_context(d, Some("banto-seat"), banto);
        let lane = register_context(d, Some("lane"), Some(seat), amy);
        let other = register_context(d, Some("other-lane"), Some(seat), amy);
        {
            let db = d.kernel_db().lock();
            db.update_performer(lane, Some(coder)).unwrap();
            db.update_performer(other, Some(sibling)).unwrap();
        }
        let caller = move |actor| crate::kj::KjCaller {
            principal_id: actor, actor_id: actor, reviewer_id: None, context_id: Some(lane),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        (lane, [amy, banto, coder, sibling], caller)
    }

    /// `kj context set --egress-allow` follows the one rule: the lane's
    /// senpai holder (banto) and its lineage root (amy) may; the lane's own
    /// performer and a sibling may not, and the refusal names the rule.
    #[tokio::test]
    async fn context_set_egress_follows_the_one_authority_rule() {
        let d = test_dispatcher().await;
        let (lane, [amy, banto, coder, sibling], caller) = authority_fixture(&d);
        let lane_ref = lane.to_hex();
        for refused in [coder, sibling] {
            for (argv, act) in [
                (vec![s("context"), s("set"), lane_ref.clone(), s("--egress-allow"), s("crates.io")], "change its egress list"),
            ] {
                let result = d.dispatch(&argv, &caller(refused)).await;
                assert!(!result.is_ok(), "{argv:?}");
                assert_eq!(result.message(), format!(
                    "kj context set: only lane ({})'s senpai (banto) or its lineage root (amy) may {act}", lane.short()
                ));
            }
        }
        let row = d.kernel_db().lock().get_context(lane).unwrap().unwrap();
        assert_eq!(row.performer, Some(coder));
        assert!(d.kernel_db().lock().list_context_egress(lane).unwrap().is_empty());

        for (allowed, host) in [(banto, "crates.io"), (amy, "example.org")] {
            let egress = d.dispatch(&[s("context"), s("set"), lane_ref.clone(), s("--egress-allow"), s(host)], &caller(allowed)).await;
            assert!(egress.is_ok(), "{}", egress.message());
        }
        assert_eq!(d.kernel_db().lock().list_context_egress(lane).unwrap(), vec!["crates.io".to_string(), "example.org".to_string()]);
    }

    /// Rotate and archive follow the same rule. A sibling may do neither; the
    /// senpai's holder may do both, and the lane's own performer archives it
    /// too (`a_performer_archives_its_own_context_of_any_type`).
    #[tokio::test]
    async fn rotate_and_archive_follow_the_one_authority_rule() {
        let d = test_dispatcher().await;
        let (lane, [_amy, banto, coder, sibling], caller) = authority_fixture(&d);
        let confirmed = |actor| crate::kj::KjCaller { confirmed: true, ..caller(actor) };
        let rule = |act: &str| format!("only lane ({})'s senpai (banto) or its lineage root (amy) may {act}", lane.short());
        let rotate = d.dispatch(&[s("context"), s("rotate"), lane.to_hex()], &caller(sibling)).await;
        assert!(!rotate.is_ok());
        assert_eq!(rotate.message(), format!("kj context rotate: {}; its performer may also rotate it", rule("rotate it")));
        let _ = coder;
        let archive = d.dispatch(&[s("context"), s("archive"), lane.to_hex()], &confirmed(sibling)).await;
        assert!(!archive.is_ok());
        assert_eq!(archive.message(), format!(
            "kj context archive: only lane ({})'s senpai (banto), its own performer (coder), or its lineage root (amy) may archive it",
            lane.short()
        ));
        assert!(!d.kernel_db().lock().get_context(lane).unwrap().unwrap().is_archived());
        let archive = d.dispatch(&[s("context"), s("archive"), lane.to_hex()], &confirmed(banto)).await;
        assert!(archive.is_ok(), "{}", archive.message());
        assert!(d.kernel_db().lock().get_context(lane).unwrap().unwrap().is_archived());
    }

    /// A context's own performer may archive it; another character may not.
    #[tokio::test]
    async fn a_performer_archives_its_own_context() {
        let d = test_dispatcher().await;
        let (lane, [_amy, _banto, coder, sibling], caller) = authority_fixture(&d);
        let confirmed = |actor| crate::kj::KjCaller { confirmed: true, ..caller(actor) };
        let archive = |target: ContextId, actor| {
            let d = &d;
            let call = confirmed(actor);
            async move { d.dispatch(&[s("context"), s("archive"), target.to_hex()], &call).await }
        };

        let other = archive(lane, sibling).await;
        assert!(!other.is_ok(), "another character does not archive it");
        assert!(other.message().contains("may archive it"), "{}", other.message());
        assert!(!d.kernel_db().lock().get_context(lane).unwrap().unwrap().is_archived());
        let own = archive(lane, coder).await;
        assert!(own.is_ok(), "{}", own.message());
        assert!(d.kernel_db().lock().get_context(lane).unwrap().unwrap().is_archived());
    }

    #[tokio::test]
    async fn context_create_basic() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("child-ctx")], &c)
            .await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("child-ctx"),
            "msg: {}",
            result.message()
        );
        let KjResult::Ok { data: Some(data), .. } = &result else {
            panic!("context create returns its id in structured data: {result:?}");
        };
        let created_id = data["context_id"]
            .as_str()
            .and_then(|id| kaijutsu_types::ContextId::parse(id).ok());
        assert!(created_id.is_some(), "context_id: {data}");

        // Verify it's in the DB
        let db = d.kernel_db().lock();
        let contexts = db.list_active_contexts().unwrap();
        assert!(
            contexts
                .iter()
                .any(|r| r.label.as_deref() == Some("child-ctx"))
        );
    }

    /// Without `--parent`, a created context's parent is the caller's current
    /// context.
    #[tokio::test]
    async fn context_create_defaults_parent_to_the_callers_current_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("default-parent"), None, principal);
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);

        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("default-child")], &c)
            .await;
        assert!(result.is_ok(), "{}", result.message());

        let db = d.kernel_db().lock();
        let child = db.find_context_by_label("default-child").unwrap().unwrap();
        assert_eq!(child.forked_from, Some(parent));
    }

    /// `--top` is gone (spec answer 2): `--senpai <ctx>` names any other
    /// senpai the caller has authority over.
    #[tokio::test]
    async fn context_create_has_no_top_flag() {
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("no-top-parent"), None, PrincipalId::new());
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("top-child"), s("--top")], &caller_with_context(parent)).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("unexpected argument '--top'"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("top-child").unwrap().is_none());
    }

    /// The new context's senpai is the context it is created from, whatever
    /// `--parent` names: `--parent` is provenance only.
    #[tokio::test]
    async fn context_create_makes_the_callers_context_the_senpai() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let caller_ctx = register_context(&d, Some("senpai-caller"), None, principal);
        let elsewhere = register_context(&d, Some("senpai-elsewhere"), None, principal);
        let c = caller_with_context(caller_ctx);
        crate::kj::test_helpers::give_character(&d, &c);

        let default = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kohai-default")], &c).await;
        assert!(default.is_ok(), "{}", default.message());
        let named = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kohai-parented"), s("--parent"), s("senpai-elsewhere")], &c).await;
        assert!(named.is_ok(), "{}", named.message());

        let db = d.kernel_db().lock();
        let default = db.find_context_by_label("kohai-default").unwrap().unwrap();
        assert_eq!((default.forked_from, db.senpai_of(default.context_id).unwrap()), (Some(caller_ctx), Some(caller_ctx)));
        let named = db.find_context_by_label("kohai-parented").unwrap().unwrap();
        assert_eq!(named.forked_from, Some(elsewhere), "--parent still sets provenance");
        assert_eq!(db.senpai_of(named.context_id).unwrap(), Some(caller_ctx), "but the senpai is the context the create ran from");
    }

    /// A create from no context has no senpai to name, and the kernel does
    /// not guess one: it refuses and commits nothing.
    #[tokio::test]
    async fn context_create_with_no_calling_context_refuses_instead_of_guessing_a_senpai() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        register_context(&d, Some("only-parent"), None, principal);
        let caller = crate::kj::KjCaller { context_id: None, ..test_caller() };
        crate::kj::test_helpers::give_character(&d, &caller);
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("stray"), s("--parent"), s("only-parent")], &caller).await;
        assert!(!result.is_ok(), "{}", result.message());
        assert!(result.message().contains("senpai"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("stray").unwrap().is_none());
    }

    /// A create with no current context and no `--parent` refuses
    /// instead of minting a stray root context — only `ensure_root_contexts`
    /// does that, at boot.
    #[tokio::test]
    async fn context_create_refuses_with_no_context_and_no_parent() {
        let d = test_dispatcher().await;
        let caller = crate::kj::KjCaller {
            context_id: None,
            ..test_caller()
        };
        crate::kj::test_helpers::give_character(&d, &caller);

        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("orphan")], &caller)
            .await;
        assert!(!result.is_ok(), "a parentless create must refuse");
        assert!(
            result.message().contains("--parent"),
            "the refusal must name --parent: {}",
            result.message()
        );
        assert!(
            d.kernel_db().lock().find_context_by_label("orphan").unwrap().is_none(),
            "a refused create must not commit a context"
        );
    }

    /// An empty `--parent ""` is treated as `.` (current) by
    /// `resolve_context_arg`, so it only refuses when the caller also has
    /// no current context to resolve to.
    #[tokio::test]
    async fn context_create_refuses_with_empty_parent_and_no_current_context() {
        let d = test_dispatcher().await;
        let caller = crate::kj::KjCaller {
            context_id: None,
            ..test_caller()
        };

        let result = d
            .dispatch(
                &[s("context"), s("create"), s("kohai-tester"), s("--name"), s("empty-parent"), s("--parent"), s("")],
                &caller,
            )
            .await;
        assert!(!result.is_ok(), "--parent \"\" with no current context must refuse");
        assert!(
            d.kernel_db().lock().find_context_by_label("empty-parent").unwrap().is_none(),
            "a refused create must not commit a context"
        );
    }

    #[tokio::test]
    async fn cancelled_context_create_reports_the_committed_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("cancelled-create-parent"), None, principal);
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        c.cancel.cancel();

        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("cancelled-create-child")], &c)
            .await;

        assert!(!result.is_ok(), "cancelled create must report partial completion");
        assert!(result.message().contains("was committed"), "{}", result.message());
        assert!(result.message().contains("lifecycle was cancelled"), "{}", result.message());
        assert!(
            d.kernel_db().lock().find_context_by_label("cancelled-create-child").unwrap().is_some(),
            "the context remains committed for diagnosis"
        );
    }

    #[tokio::test]
    async fn context_create_reports_rc_admission_write_failure_after_committing_context() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("rc-admission-fault-parent"), None, principal);
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        {
            let mut db = d.kernel_db().lock();
            db.conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
                AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
                _ => Authorization::Allow,
            })).unwrap();
        }

        let result = d.dispatch(
            &[s("context"), s("create"), s("kohai-tester"), s("--name"), s("rc-admission-fault-child")], &c,
        ).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "rc admission fault must not report a clean create");
        assert!(result.message().contains("was committed"), "{}", result.message());
        assert!(result.message().contains("could not settle"), "{}", result.message());
        assert!(
            d.kernel_db().lock().find_context_by_label("rc-admission-fault-child").unwrap().is_some(),
            "the already committed context remains available for diagnosis and rebind"
        );
    }

    /// A context's character is fixed by its instance, so `kj context set`
    /// has no `--as`: the flag is unknown, and nothing changes.
    #[tokio::test]
    async fn context_set_has_no_as_flag() {
        let d = test_dispatcher().await;
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: "coder".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("review-work"), coder);
        let caller = crate::kj::test_helpers::confirmed_caller(context);
        let refused = d.dispatch(&[s("context"), s("set"), s("."), s("--as"), s("coder")], &caller).await;
        assert!(!refused.is_ok() && refused.message().contains("--as"), "{}", refused.message());
        assert!(refused.message().contains("unexpected argument"), "{}", refused.message());
        let help = d.dispatch(&[s("context"), s("set"), s("--help")], &caller).await;
        assert!(!help.message().contains("--as"), "{}", help.message());
        assert_eq!(d.kernel_db().lock().get_context(context).unwrap().unwrap().performer, Some(coder));
    }

    /// Another live root, outside the target's lineage, has no authority
    /// over it: neither half of the rule names it.
    #[tokio::test]
    async fn a_root_outside_the_lineage_cannot_change_the_egress_list() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let bob = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: bob, name: "bob".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("routed"), amy);
        let caller = |actor| crate::kj::KjCaller {
            principal_id: actor, actor_id: actor, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let allow = [s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")];
        let refused = d.dispatch(&allow, &caller(bob)).await;
        assert!(!refused.is_ok() && refused.message().contains("or its lineage root (amy) may change its egress list"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_context_egress(context).unwrap().is_empty());
        let by_root = d.dispatch(&allow, &caller(amy)).await;
        assert!(by_root.is_ok(), "{}", by_root.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);
    }

    /// A root character is a model context: a senpai can assign it as the
    /// performer of a kohai it creates, and the instance records it.
    #[tokio::test]
    async fn a_root_character_can_be_assigned_as_a_performer() {
        let d = test_dispatcher().await;
        let banto = PrincipalId::new();
        let sovereign = PrincipalId::new();
        for (principal_id, name) in [(banto, "banto"), (sovereign, "sovereign")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        d.kernel_db().lock().update_character_root(sovereign, true).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("banto-directed-2"), banto);
        let banto_caller = crate::kj::KjCaller {
            principal_id: banto, actor_id: banto, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let refused = d.dispatch(&[s("context"), s("create"), s("sovereign"), s("--name"), s("sovereign-lane")], &banto_caller).await;
        assert!(refused.is_ok(), "a root can be assigned: {}", refused.message());
        let lane = d.kernel_db().lock().find_context_by_label("sovereign-lane").unwrap()
            .expect("the kohai exists");
        assert_eq!(
            d.kernel_db().lock().context_character(lane.context_id).unwrap().unwrap().principal_id,
            sovereign,
            "the instance's character is the root"
        );
    }

    /// A person runs no model turns in contexts they perform, so self-review
    /// checks do not apply.
    #[tokio::test]
    async fn a_person_performs_a_context_of_any_type_under_their_root_console() {
        let d = test_dispatcher().await;
        let amy = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: amy, name: "owner".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().update_character_root(amy, true).unwrap();
        let context = register_context(&d, Some("owner-root"), None, amy);
        d.kernel_db().lock().update_performer(context, Some(amy)).unwrap();
        let caller = crate::kj::KjCaller {
            principal_id: amy, actor_id: amy, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let created = d.dispatch(&[s("context"), s("create"), s("owner"), s("--name"), s("owner-lane")], &caller).await;
        assert!(created.is_ok(), "a person performs a context under their root console: {}", created.message());
        let lane = d.kernel_db().lock().find_context_by_label("owner-lane").unwrap().expect("the context exists");
        assert_eq!(d.kernel_db().lock().context_character(lane.context_id).unwrap().unwrap().principal_id, amy);
        assert_eq!(lane.senpai_ctx, Some(context), "it answers to the context it was opened from");
    }

    /// A person's shell child under their own root console is performed by
    /// the person and runs the person's directory, so it carries the person's
    /// whole loadout.
    #[tokio::test]
    async fn a_root_character_performs_a_shell_child_under_its_own_root() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let amy = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: amy, name: "owner".into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().update_character_root(amy, true).unwrap();
        let context = register_context(&d, Some("owner-root"), None, amy);
        d.kernel_db().lock().update_performer(context, Some(amy)).unwrap();
        let caller = crate::kj::KjCaller {
            principal_id: amy, actor_id: amy, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let created = d.dispatch(
            &[s("context"), s("create"), s("owner"), s("--name"), s("owner-root-shell")],
            &caller,
        ).await;
        assert!(created.is_ok(), "a root performs its own shell child: {}", created.message());
        let shell = d.kernel_db().lock().find_context_by_label("owner-root-shell").unwrap().expect("the shell exists");
        assert_eq!(d.kernel_db().lock().context_character(shell.context_id).unwrap().unwrap().principal_id, amy);
        // The shell child runs the person's own directory, and so carries
        // the person's whole loadout, the shell facades among it.
        let runs = approval_ledger::rc_runs::list_runs(d.kernel_db().lock().conn_for_ledger()).unwrap();
        let run = runs.iter().find(|r| r.context_id == shell.context_id.as_bytes() && r.verb == "create").expect("the shell's create run");
        assert_eq!(run.rc_dir, "person", "a person's shell child runs person/");
        let binding = d.dispatch(&[s("binding"), s("show"), shell.context_id.to_hex()], &caller).await;
        assert!(binding.is_ok(), "{}", binding.message());
        for facade in ["shell", "submit_input", "edit_input"] {
            assert!(binding.message().contains(facade), "the shell child holds facade:{facade}: {}", binding.message());
        }
        assert!(binding.message().contains("operator"), "and the person's authorities: {}", binding.message());
    }

    /// `--consent` is retired: the turn loop's only reader of consent mode
    /// (the iteration cap) is gone, and nothing else ever branched on it.
    /// `kj context set` must refuse the flag as unknown clap input, not
    /// silently accept and discard it.
    #[tokio::test]
    async fn context_set_rejects_the_retired_consent_flag() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("consent-gone"), None, principal);
        let c = caller_with_context(ctx);
        let result = d
            .dispatch(&[s("context"), s("set"), s("."), s("--consent"), s("autonomous")], &c)
            .await;
        assert!(!result.is_ok(), "{}", result.message());
        assert!(
            result.message().to_lowercase().contains("unexpected argument")
                || result.message().contains("--consent"),
            "expected an unknown-argument refusal, got: {}",
            result.message()
        );
    }

    /// `kj context info` shows the egress list — an explicit "none" when
    /// empty, then the granted hosts after `--egress-allow`. The caller
    /// must be the context's lineage root to grant it, so this runs as
    /// `amy`, `register_rooted_context`'s root character.
    #[tokio::test]
    async fn context_info_shows_the_egress_list() {
        let d = test_dispatcher().await;
        let amy_id = test_reviewer_principal();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-info"), amy_id);
        let caller = crate::kj::KjCaller {
            principal_id: amy_id, actor_id: amy_id, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        };

        let result = d.dispatch(&[s("context"), s("info")], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("Egress:  none"), "{}", result.message());
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("context info has data") };
        assert_eq!(data["egress"], serde_json::json!([]));

        let set = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &caller).await;
        assert!(set.is_ok(), "{}", set.message());
        let result = d.dispatch(&[s("context"), s("info")], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("Egress:\n  crates.io"), "{}", result.message());
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("context info has data") };
        assert_eq!(data["egress"], serde_json::json!(["crates.io"]));
    }

    /// amy (a root) plays her root context; banto plays a `default` seat
    /// created from it, configured in every way rotation carries.
    struct RotationFixture {
        d: std::sync::Arc<crate::kj::KjDispatcher>,
        amy: PrincipalId,
        banto: PrincipalId,
        coder: PrincipalId,
        root: ContextId,
        seat: ContextId,
    }

    async fn rotation_fixture() -> RotationFixture {
        rotation_fixture_persisting_bindings(true).await
    }

    /// `persist_bindings: false` leaves the broker's bindings in memory, so
    /// every successor reads back with no loadout.
    async fn rotation_fixture_persisting_bindings(persist_bindings: bool) -> RotationFixture {
        rotation_fixture_slotted(persist_bindings, &["model"]).await
    }

    /// The rotation fixture whose character `banto` has slots for `roles`.
    async fn rotation_fixture_slotted(persist_bindings: bool, roles: &[&str]) -> RotationFixture {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        if persist_bindings {
            d.kernel().broker().set_db(d.kernel_db().clone()).await;
        }
        d.kernel().mount("/tmp/seat", crate::vfs::backends::MemoryBackend::new()).await;
        let [amy, banto, coder, judge] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        let db = d.kernel_db().lock();
        for (principal_id, name, root) in [(amy, "amy", true), (banto, "banto", false), (coder, "coder", false), (judge, "judge", false)] {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(if root { "person" } else { "kohai" }.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: s(name), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root,
            }).unwrap();
        }
        drop(db);
        let root = register_context(&d, Some("amy"), None, amy);
        let seat = register_context(&d, Some("banto"), Some(root), amy);
        let db = d.kernel_db().lock();
        db.update_performer(root, Some(amy)).unwrap();
        db.seed_test_slots(banto, "mock", "mock-banto", roles).unwrap();
        db.update_performer(seat, Some(banto)).unwrap();
        db.update_settings(seat, Some("seat prompt")).unwrap();
        db.set_context_env(seat, "SEAT_VAR", "kept").unwrap();
        db.set_context_env(seat, "ROTATED_FROM", "an-older-seat").unwrap();
        db.add_context_egress(seat, "api.example.com").unwrap();
        db.upsert_context_shell(&crate::kernel_db::ContextShellRow { context_id: seat, cwd: Some(s("/tmp/seat")), updated_at: 1 }).unwrap();
        db.promote_context(seat).unwrap();
        drop(db);
        RotationFixture { d, amy, banto, coder, root, seat }
    }

    fn rotation_caller(context: ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
        crate::kj::KjCaller {
            principal_id: actor, actor_id: actor, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: true,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// `kj context rotate` replaces a seat with a successor of the same
    /// character with slots copied fresh, carrying its whole configuration,
    /// takes its label and ring seat, names the predecessor in
    /// `ROTATED_FROM`, and archives it.
    async fn rotate_carries_the_seat_to_its_successor_body() {
        let f = rotation_fixture().await;
        let before = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
        // The character's slots move to another model after the seat was bound:
        // the running seat keeps its slots, the successor copies the new ones.
        f.d.kernel_db().lock().seed_test_slots(f.banto, "mock", "mock-banto-next", &["model"]).unwrap();
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        assert_eq!(data["rotated_from"], f.seat.to_hex());

        let db = f.d.kernel_db().lock();
        let old = db.get_context(f.seat).unwrap().unwrap();
        assert!(old.archived_at.is_some(), "the predecessor is archived");
        assert_eq!(old.promoted_at, None);
        let new = db.get_context(successor).unwrap().unwrap();
        assert_eq!(new.label.as_deref(), Some("banto"), "the label follows the live holder");
        assert_eq!(db.resolve_context("banto").unwrap(), successor);
        assert!(new.archived_at.is_none());
        assert!(new.promoted_at.is_some(), "the successor takes the ring seat");
        assert_eq!(new.forked_from, Some(f.root), "created from the predecessor's own parent");
        assert_eq!(new.performer, before.performer);
        assert_eq!(db.senpai_of(successor).unwrap(), db.senpai_of(before.context_id).unwrap());
        assert_eq!(new.system_prompt.as_deref(), Some("seat prompt"));
        assert_eq!(new.workspace_id, before.workspace_id);
        let env: std::collections::HashMap<_, _> = db.get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
        assert_eq!(env.get("SEAT_VAR").map(String::as_str), Some("kept"));
        assert_eq!(env.get("ROTATED_FROM"), Some(&f.seat.to_hex()), "names the predecessor it replaced, by id");
        assert_eq!(db.get_context_shell(successor).unwrap().and_then(|shell| shell.cwd).as_deref(), Some("/tmp/seat"));
        let model_of = |ctx| match crate::model_resolution::context_model(&db, ctx).unwrap() {
            crate::model_resolution::ContextModelLookup::Model(m) => m.model,
            other => panic!("expected a model, got {other:?}"),
        };
        assert_eq!(model_of(f.seat), "mock-banto", "the predecessor keeps the slots it was made with");
        assert_eq!(model_of(successor), "mock-banto-next", "the successor's slots are copied fresh from the character");
        assert_eq!(
            db.context_character(successor).unwrap().unwrap().principal_id,
            db.context_character(f.seat).unwrap().unwrap().principal_id,
            "the successor is the same character"
        );
        assert_eq!(db.list_context_egress(successor).unwrap(), [s("api.example.com")], "egress hosts carry over");
        assert_eq!(db.get_character(f.amy).unwrap().unwrap().root_ctx, Some(f.root), "other consoles stay");
        drop(db);
        assert!(f.d.has_usable_loadout(successor).unwrap(), "the create lifecycle ran on the successor");
        let drift = f.d.drift_router().read();
        assert_eq!(drift.get(successor).and_then(|h| h.label.clone()).as_deref(), Some("banto"));
        assert_eq!(drift.get(f.seat).map(|h| h.state), Some(ContextState::Archived));
    }

    /// `kj context rotate --migrate --drop ...` carries the conversation into
    /// the successor without its old instructions or its bulk. The stubs name
    /// the archived predecessor's blocks, which stay readable, and a note
    /// says what moved.
    async fn rotate_migrate_carries_the_conversation_without_the_bulk_body() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role, Status, ToolKind};
        let f = rotation_fixture().await;
        let store = f.d.block_store();
        store.create_document(f.seat, crate::DocumentKind::Conversation, None).unwrap();
        let system = PrincipalId::system();
        let put = |snap: BlockSnapshot| {
            let principal = snap.id.principal_id;
            let after = store.last_block_id(f.seat);
            store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
        };
        put(BlockSnapshot::text(BlockId::new(f.seat, system, 0), None, Role::System, "OLD STANCE"));
        let ask = put(BlockSnapshot::text(BlockId::new(f.seat, f.amy, 0), None, Role::User, "read the log"));
        let call = put(BlockSnapshot::tool_call(
            BlockId::new(f.seat, f.banto, 0), None, ToolKind::Shell, "shell",
            serde_json::json!({"code": "cat log"}), Role::Model, Some(s("toolu_1")),
        ));
        let stdout = "L".repeat(8000);
        let mut result = BlockSnapshot::tool_result(
            BlockId::new(f.seat, system, 1), call, ToolKind::Shell, &stdout, false, Some(0), Some(s("toolu_1")),
        );
        result.model_content = Some(serde_json::json!({"stdout": stdout, "exit_code": 0}).to_string());
        let result = put(result);
        let mut image = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 1), None, Role::Asset, "cafebeef");
        image.content_type = ContentType::Media;
        put(image);
        let answer = put(BlockSnapshot::text(BlockId::new(f.seat, f.banto, 2), None, Role::Model, "the log is all Ls"));

        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--migrate"), s("--drop"), s("images,tool_results")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());

        let blocks = store.block_snapshots(successor).unwrap();
        let carried = |id: BlockId| blocks.iter().find(|b| b.id == BlockId::new(successor, id.principal_id, id.seq)).cloned();
        assert_eq!(carried(ask).map(|b| b.content).as_deref(), Some("read the log"));
        assert_eq!(carried(answer).map(|b| b.content).as_deref(), Some("the log is all Ls"));
        assert!(carried(call).is_some(), "the call is carried");
        assert!(!blocks.iter().any(|b| b.content == "OLD STANCE"), "the old instructions stay behind");
        assert!(!blocks.iter().any(|b| b.content_type == ContentType::Media), "the image is dropped");
        assert!(
            blocks.iter().any(|b| b.role == Role::System && b.kind == BlockKind::Text && b.status == Status::Done),
            "the create lifecycle wrote fresh instructions"
        );

        let slim = carried(result).expect("the result is carried as a stub");
        let sent: serde_json::Value = serde_json::from_str(slim.model_content.as_deref().unwrap()).unwrap();
        assert_eq!(sent["exit_code"], 0);
        let read = sent["dropped"]["read"].as_str().unwrap().to_string();
        assert_eq!(read, format!("kj block read '{}'", result.to_key()));
        let key = read.trim_start_matches("kj block read ").trim_matches('\'');
        let original = f.d.dispatch(&[s("block"), s("read"), s(key)], &rotation_caller(successor, f.banto)).await;
        assert!(
            original.is_ok() && original.message().contains("LLLLLLLL"),
            "the archived predecessor's block reads back: {}",
            original.message()
        );

        let note = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Notification && b.content.contains("migrated"))
            .expect("a note says the conversation was migrated");
        assert!(note.content.contains("1 tool result bodies") && note.content.contains("1 images"), "{}", note.content);
        let env: std::collections::HashMap<_, _> =
            f.d.kernel_db().lock().get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
        assert_eq!(env.get("ROTATED_MIGRATED").map(String::as_str), Some("1"), "rc can tell the history came along");
    }

    /// Seed the rotation fixture's seat with an earlier turn's thinking, a
    /// big shell-less tool result and an image, then a new question.
    fn seed_bulk(f: &RotationFixture) -> kaijutsu_types::BlockId {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role, ToolKind};
        let store = f.d.block_store();
        store.create_document(f.seat, crate::DocumentKind::Conversation, None).unwrap();
        let put = |snap: BlockSnapshot| {
            let principal = snap.id.principal_id;
            let after = store.last_block_id(f.seat);
            store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
        };
        put(BlockSnapshot::text(BlockId::new(f.seat, f.amy, 0), None, Role::User, "look"));
        let mut thinking = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 0), None, Role::Model, "THOUGHT");
        thinking.kind = BlockKind::Thinking;
        thinking.signature = Some(s("sig"));
        put(thinking);
        let call = put(BlockSnapshot::tool_call(
            BlockId::new(f.seat, f.banto, 1), None, ToolKind::Mcp, "screenshot",
            serde_json::json!({}), Role::Model, Some(s("toolu_1")),
        ));
        let result = put(BlockSnapshot::tool_result(
            BlockId::new(f.seat, PrincipalId::system(), 0), call, ToolKind::Mcp, &"P".repeat(4000),
            false, Some(0), Some(s("toolu_1")),
        ));
        let mut image = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 2), None, Role::Asset, "cafebeef");
        image.content_type = ContentType::Media;
        put(image);
        put(BlockSnapshot::text(BlockId::new(f.seat, f.amy, 1), None, Role::User, "next"));
        result
    }

    /// What the successor kept of `seed_bulk`: (thinking, image, result text).
    fn kept_bulk(f: &RotationFixture, result: kaijutsu_types::BlockId) -> (bool, bool, String) {
        use kaijutsu_types::{BlockId, BlockKind, ContentType};
        let successor = f.d.kernel_db().lock().resolve_context("banto").unwrap();
        let blocks = f.d.block_store().block_snapshots(successor).unwrap();
        let carried = BlockId::new(successor, result.principal_id, result.seq);
        (
            blocks.iter().any(|b| b.kind == BlockKind::Thinking),
            blocks.iter().any(|b| b.content_type == ContentType::Media),
            blocks.iter().find(|b| b.id == carried).expect("the result is carried").content.clone(),
        )
    }

    /// `--migrate` alone drops images, tool result bulk and earlier thinking.
    async fn rotate_migrate_drops_the_bulk_by_default_body() {
        let f = rotation_fixture().await;
        let result = seed_bulk(&f);
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let (thinking, image, text) = kept_bulk(&f, result);
        assert!(!thinking && !image, "thinking {thinking}, image {image}");
        assert!(text.starts_with("[dropped: 4000 bytes;"), "{text}");
    }

    /// `--drop none` carries everything.
    async fn rotate_migrate_drop_none_keeps_everything_body() {
        let f = rotation_fixture().await;
        let result = seed_bulk(&f);
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--migrate"), s("--drop"), s("none")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let (thinking, image, text) = kept_bulk(&f, result);
        assert!(thinking && image, "thinking {thinking}, image {image}");
        assert_eq!(text, "P".repeat(4000));
    }

    #[test]
    fn rotate_migrate_drops_the_bulk_by_default() {
        crate::on_rc_thread(rotate_migrate_drops_the_bulk_by_default_body);
    }

    #[test]
    fn rotate_migrate_drop_none_keeps_everything() {
        crate::on_rc_thread(rotate_migrate_drop_none_keeps_everything_body);
    }

    /// A plain rotation after a migrating one carries no history, so its
    /// successor does not inherit `ROTATED_MIGRATED` with the env.
    async fn a_plain_rotation_after_a_migration_is_not_marked_migrated_body() {
        let f = rotation_fixture().await;
        f.d.block_store().create_document(f.seat, crate::DocumentKind::Conversation, None).unwrap();
        let env_of = |ctx| -> std::collections::HashMap<String, String> {
            f.d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
        };
        let migrated = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(migrated.is_ok(), "{}", migrated.message());
        let first = f.d.kernel_db().lock().resolve_context("banto").unwrap();
        assert_eq!(env_of(first).get("ROTATED_MIGRATED").map(String::as_str), Some("1"));

        let plain = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(first, f.banto)).await;
        assert!(plain.is_ok(), "{}", plain.message());
        let second = f.d.kernel_db().lock().resolve_context("banto").unwrap();
        assert_ne!(second, first);
        assert_eq!(env_of(second).get("ROTATED_MIGRATED"), None, "a plain rotation is not a migration");
    }

    #[test]
    fn a_plain_rotation_after_a_migration_is_not_marked_migrated() {
        crate::on_rc_thread(a_plain_rotation_after_a_migration_is_not_marked_migrated_body);
    }

    /// `--handoff <text>` writes the brief into the successor as a system
    /// notification, sets `ROTATED_HANDOFF=1`, and does not leak that env mark
    /// to a subsequent plain rotation.
    async fn rotate_handoff_writes_brief_sets_env_and_does_not_leak_body() {
        let f = rotation_fixture().await;
        let env_of = |ctx| -> std::collections::HashMap<String, String> {
            f.d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
        };
        let brief = "Objective: watch kernel.\nNext: check nagaya embeddings.";
        let res = f.d.dispatch(
            &[s("context"), s("rotate"), s("--handoff"), s(brief)],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(res.is_ok(), "{}", res.message());
        let first = f.d.kernel_db().lock().resolve_context("banto").unwrap();
        assert_eq!(env_of(first).get("ROTATED_HANDOFF").map(String::as_str), Some("1"));

        let blocks = f.d.block_store().get(first).expect("successor doc").doc.blocks_ordered();
        let handoff_block = blocks.iter().find(|b| {
            b.role == kaijutsu_types::Role::System
                && b.kind == kaijutsu_types::BlockKind::Notification
                && b.content.contains(brief)
        });
        assert!(handoff_block.is_some(), "successor should contain the handoff notification: {blocks:?}");

        let plain = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(first, f.banto)).await;
        assert!(plain.is_ok(), "{}", plain.message());
        let second = f.d.kernel_db().lock().resolve_context("banto").unwrap();
        assert_ne!(second, first);
        assert_eq!(env_of(second).get("ROTATED_HANDOFF"), None, "a plain rotation must not inherit ROTATED_HANDOFF");
    }

    #[test]
    fn rotate_handoff_writes_brief_sets_env_and_does_not_leak() {
        crate::on_rc_thread(rotate_handoff_writes_brief_sets_env_and_does_not_leak_body);
    }

    /// Without `--migrate`, `--drop` has nothing to act on and is refused.
    async fn rotate_drop_needs_migrate_body() {
        let f = rotation_fixture().await;
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--drop"), s("images")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(!rotated.is_ok() && rotated.message().contains("--migrate"), "{}", rotated.message());
    }

    #[test]
    fn rotate_migrate_carries_the_conversation_without_the_bulk() {
        crate::on_rc_thread(rotate_migrate_carries_the_conversation_without_the_bulk_body);
    }

    #[test]
    fn rotate_drop_needs_migrate() {
        crate::on_rc_thread(rotate_drop_needs_migrate_body);
    }

    /// Seed the seat with `turns` turns: a user line `U<i>`, thinking, a
    /// `read` tool call naming `f<i>.rs` and its result, then a model line
    /// `M<i>`, after one system instruction.
    fn seed_story(f: &RotationFixture, turns: usize) {
        use kaijutsu_types::{BlockId, BlockSnapshot, BlockKind, Role, ToolKind};
        let store = f.d.block_store();
        store.create_document(f.seat, crate::DocumentKind::Conversation, None).unwrap();
        let put = |snap: BlockSnapshot| {
            let principal = snap.id.principal_id;
            let after = store.last_block_id(f.seat);
            store.insert_from_snapshot_as(f.seat, snap, after.as_ref(), Some(principal)).unwrap()
        };
        put(BlockSnapshot::text(BlockId::new(f.seat, PrincipalId::system(), 0), None, Role::System, "OLD STANCE"));
        for i in 0..turns as u64 {
            put(BlockSnapshot::text(BlockId::new(f.seat, f.amy, i), None, Role::User, format!("U{i}")));
            let mut thinking = BlockSnapshot::text(BlockId::new(f.seat, f.banto, i * 10), None, Role::Model, format!("THOUGHT{i}"));
            thinking.kind = BlockKind::Thinking;
            thinking.signature = Some(s("sig"));
            put(thinking);
            let call = put(BlockSnapshot::tool_call(
                BlockId::new(f.seat, f.banto, i * 10 + 1), None, ToolKind::Builtin, "read",
                serde_json::json!({"path": format!("f{i}.rs")}), Role::Model, Some(format!("toolu_{i}")),
            ));
            put(BlockSnapshot::tool_result(
                BlockId::new(f.seat, PrincipalId::system(), i + 1), call, ToolKind::Builtin,
                &format!("BODY{i}"), false, Some(0), Some(format!("toolu_{i}")),
            ));
            put(BlockSnapshot::text(BlockId::new(f.seat, f.banto, i * 10 + 2), None, Role::Model, format!("M{i}")));
        }
    }

    /// Register a recording mock provider; the handle reads each prompt sent.
    async fn recording_mock(f: &RotationFixture) -> std::sync::Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>> {
        recording_mock_with_systems(f).await.0
    }

    /// A recording mock provider; the handles read each prompt and each
    /// system instruction sent.
    async fn recording_mock_with_systems(
        f: &RotationFixture,
    ) -> (
        std::sync::Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
        std::sync::Arc<parking_lot::Mutex<Vec<Option<String>>>>,
    ) {
        use crate::llm::{MockClient, Provider};
        let (mock, sent) = MockClient::new("THE SUMMARY").recording_sent_messages();
        let (mock, systems) = mock.recording_sent_systems();
        f.d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        (sent, systems)
    }

    fn successor_of(rotated: &KjResult) -> ContextId {
        let KjResult::Ok { data: Some(data), .. } = rotated else { panic!("rotate returns ids: {rotated:?}") };
        ContextId::parse(data["context_id"].as_str().unwrap()).unwrap()
    }

    /// `--compact --keep 2` summarizes everything before the last two turns,
    /// and carries those turns as user and model text: the summary first, the
    /// text in order, no tool or thinking blocks, then a note that counts
    /// what was left out and names the files its tool calls named.
    async fn rotate_compact_carries_a_summary_and_the_recent_text_body() {
        use kaijutsu_types::{BlockKind, DriftKind, Role};
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 5);
        let sent = recording_mock(&f).await;

        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("2")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let successor = successor_of(&rotated);
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());

        let blocks = f.d.block_store().block_snapshots(successor).unwrap();
        let first = blocks.first().unwrap();
        assert_eq!((first.kind, first.drift_kind), (BlockKind::Drift, Some(DriftKind::Distill)), "the summary comes first");
        assert_eq!(first.content, "THE SUMMARY");
        let text: Vec<&str> = blocks.iter()
            .filter(|b| b.kind == BlockKind::Text && matches!(b.role, Role::User | Role::Model))
            .map(|b| b.content.as_str()).collect();
        assert_eq!(text, ["U3", "M3", "U4", "M4"], "the last two turns, text only, in order");
        assert!(!blocks.iter().any(|b| matches!(b.kind, BlockKind::ToolCall | BlockKind::ToolResult | BlockKind::Thinking)));
        assert!(!blocks.iter().any(|b| b.content == "OLD STANCE"));
        let note = blocks.iter().find(|b| b.kind == BlockKind::Notification && b.content.starts_with("Rotated from")).expect("a carry note");
        for want in [
            "with a summary of the earlier conversation and its last 2 turns (text only)",
            "Instruction: /config/kernel/continuation.md",
            "2 tool calls, 2 tool results, 2 thinking blocks",
            "f3.rs, f4.rs",
        ] {
            assert!(note.content.contains(want), "{want} in {}", note.content);
        }
        let carry_at = blocks.iter().position(|b| b.id == note.id).unwrap();
        let last_text = blocks.iter().rposition(|b| b.content == "M4").unwrap();
        assert!(carry_at > last_text, "the note follows the carried turns");
        let env: std::collections::HashMap<_, _> =
            f.d.kernel_db().lock().get_context_env(successor).unwrap().into_iter().map(|e| (e.key, e.value)).collect();
        assert_eq!(env.get("ROTATED_MIGRATED").map(String::as_str), Some("1"));

        let sent = sent.lock();
        assert_eq!(sent.len(), 1, "one summary call");
        let prompt = serde_json::to_string(&sent[0]).unwrap();
        assert!(prompt.contains("U2") && prompt.contains("M2") && prompt.contains("BODY0"), "the earlier turns are summarized: {prompt}");
        assert!(!prompt.contains("U3") && !prompt.contains("M4") && !prompt.contains("BODY4"), "the carried turns are not: {prompt}");
        assert!(!prompt.contains("OLD STANCE"));
    }

    #[test]
    fn rotate_compact_carries_a_summary_and_the_recent_text() {
        crate::on_rc_thread(rotate_compact_carries_a_summary_and_the_recent_text_body);
    }

    /// A context with no more turns than `--keep` makes no model call and
    /// has no summary; its turns come over as text.
    async fn rotate_compact_of_a_short_context_calls_no_model_body() {
        use kaijutsu_types::{BlockKind, DriftKind};
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 2);
        let sent = recording_mock(&f).await;
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("--compact")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
        assert!(sent.lock().is_empty(), "no summary call");
        assert!(!blocks.iter().any(|b| b.drift_kind == Some(DriftKind::Distill)), "no summary block");
        let text: Vec<&str> = blocks.iter().filter(|b| b.kind == BlockKind::Text && b.role != kaijutsu_types::Role::System)
            .map(|b| b.content.as_str()).collect();
        assert_eq!(text, ["U0", "M0", "U1", "M1"]);
        let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
        assert!(note.content.contains("with its last 2 turns (text only)") && !note.content.contains("Instruction"), "{}", note.content);
    }

    #[test]
    fn rotate_compact_of_a_short_context_calls_no_model() {
        crate::on_rc_thread(rotate_compact_of_a_short_context_calls_no_model_body);
    }

    /// `--keep` needs `--compact`, `--keep 0` carries nothing, and
    /// `--compact` is not `--migrate`; each refuses before anything is made.
    async fn rotate_compact_flag_misuse_is_refused_body() {
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 3);
        let before = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
        for args in [
            vec!["--keep", "2"],
            vec!["--compact", "--keep", "0"],
            vec!["--compact", "--migrate"],
            vec!["--compact", "--drop", "images"],
        ] {
            let mut argv = vec![s("context"), s("rotate")];
            argv.extend(args.iter().map(|a| s(a)));
            let rotated = f.d.dispatch(&argv, &rotation_caller(f.seat, f.banto)).await;
            assert!(!rotated.is_ok(), "{args:?} should refuse");
        }
        assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before, "nothing was created");
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());
    }

    #[test]
    fn rotate_compact_flag_misuse_is_refused() {
        crate::on_rc_thread(rotate_compact_flag_misuse_is_refused_body);
    }

    /// A rotation.md in the character's rc directory is the summary's
    /// instruction and the note names it; without one, continuation.md is.
    async fn rotate_compact_reads_the_rc_directorys_rotation_instruction_body() {
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 4);
        let (_, systems) = recording_mock_with_systems(&f).await;
        let own = "/config/rc/kohai/rotation.md";
        crate::vfs::VfsOps::write_all(f.d.kernel().vfs().as_ref(), std::path::Path::new(own), b"Keep the plot.").await.unwrap();
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
        let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
        assert!(note.content.contains(&format!("Instruction: {own}.")), "{}", note.content);
        assert!(!note.content.contains("continuation.md"), "{}", note.content);
        assert_eq!(*systems.lock(), [Some(s("Keep the plot."))], "the summary runs under the rc directory's instruction");
    }

    #[test]
    fn rotate_compact_reads_the_rc_directorys_rotation_instruction() {
        crate::on_rc_thread(rotate_compact_reads_the_rc_directorys_rotation_instruction_body);
    }

    /// A summary that cannot be written refuses the rotation: the predecessor
    /// stays live, and no context or document is left behind.
    async fn rotate_compact_refuses_when_the_summary_fails_body() {
        // The fixture's character has no `distill` slot.
        let f = rotation_fixture().await;
        seed_story(&f, 4);
        let before = f.d.kernel_db().lock().list_all_contexts().unwrap().len();
        let docs = f.d.block_store().list_ids().len();
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(!rotated.is_ok(), "{}", rotated.message());
        assert!(rotated.message().contains("stays live"), "{}", rotated.message());
        assert_eq!(f.d.kernel_db().lock().list_all_contexts().unwrap().len(), before);
        assert_eq!(f.d.block_store().list_ids().len(), docs, "no successor document");
        let seat = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
        assert!(seat.archived_at.is_none() && seat.label.as_deref() == Some("banto"));
    }

    #[test]
    fn rotate_compact_refuses_when_the_summary_fails() {
        crate::on_rc_thread(rotate_compact_refuses_when_the_summary_fails_body);
    }

    /// An unusable rotation.md is an error, not a fall back to
    /// continuation.md.
    async fn rotate_compact_refuses_an_empty_rotation_instruction_body() {
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 4);
        recording_mock(&f).await;
        crate::vfs::VfsOps::write_all(f.d.kernel().vfs().as_ref(), std::path::Path::new("/config/rc/kohai/rotation.md"), b"  \n").await.unwrap();
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(!rotated.is_ok() && rotated.message().contains("rotation.md is empty"), "{}", rotated.message());
    }

    #[test]
    fn rotate_compact_refuses_an_empty_rotation_instruction() {
        crate::on_rc_thread(rotate_compact_refuses_an_empty_rotation_instruction_body);
    }

    /// A second compact rotation carries the first one's summary forward: the
    /// summary block is no turn, so it is summarized again, not dropped, even
    /// when `--keep` covers every turn after it.
    async fn a_second_compact_rotation_keeps_the_first_summary_body() {
        use kaijutsu_types::{BlockKind, DriftKind, Role};
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 5);
        let sent = recording_mock(&f).await;
        let first = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("2")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(first.is_ok(), "{}", first.message());
        let middle = successor_of(&first);
        let second = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("4")],
            &rotation_caller(middle, f.banto),
        ).await;
        assert!(second.is_ok(), "{}", second.message());
        let blocks = f.d.block_store().block_snapshots(successor_of(&second)).unwrap();
        let head = blocks.first().unwrap();
        assert_eq!((head.kind, head.drift_kind), (BlockKind::Drift, Some(DriftKind::Distill)), "a summary still comes first");
        let text: Vec<&str> = blocks.iter()
            .filter(|b| b.kind == BlockKind::Text && matches!(b.role, Role::User | Role::Model))
            .map(|b| b.content.as_str()).collect();
        assert_eq!(text, ["U3", "M3", "U4", "M4"]);
        let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
        assert!(note.content.contains("its last 2 turns"), "the summary is not counted as a turn: {}", note.content);
        let sent = sent.lock();
        assert_eq!(sent.len(), 2, "the second rotation summarizes the first summary");
        assert!(serde_json::to_string(&sent[1]).unwrap().contains("THE SUMMARY"));
    }

    #[test]
    fn a_second_compact_rotation_keeps_the_first_summary() {
        crate::on_rc_thread(a_second_compact_rotation_keeps_the_first_summary_body);
    }

    /// A file block in the carried turns stays behind, and the note counts it
    /// and names its path.
    async fn rotate_compact_names_a_file_block_it_leaves_behind_body() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Role};
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 3);
        let store = f.d.block_store();
        let mut file = BlockSnapshot::text(BlockId::new(f.seat, f.banto, 900), None, Role::Model, "FILE BODY");
        file.kind = BlockKind::File;
        file.file_path = Some(s("notes/lane.md"));
        let after = store.last_block_id(f.seat);
        store.insert_from_snapshot_as(f.seat, file, after.as_ref(), Some(f.banto)).unwrap();
        recording_mock(&f).await;
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
        assert!(!blocks.iter().any(|b| b.content == "FILE BODY"), "the file's content stays behind");
        let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
        assert!(note.content.contains("1 file"), "{}", note.content);
        assert!(note.content.contains("notes/lane.md"), "{}", note.content);
    }

    #[test]
    fn rotate_compact_names_a_file_block_it_leaves_behind() {
        crate::on_rc_thread(rotate_compact_names_a_file_block_it_leaves_behind_body);
    }

    /// The summary is the performer's, as a compact fork's is, even when the
    /// lineage root rotates the context.
    async fn a_compact_rotation_summary_carries_the_performer_body() {
        use kaijutsu_types::DriftKind;
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 4);
        recording_mock(&f).await;
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("banto"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.root, f.amy),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
        let summary = blocks.iter().find(|b| b.drift_kind == Some(DriftKind::Distill)).unwrap();
        assert_eq!(summary.author(), f.banto, "the summary carries the performer, not the requester");
    }

    #[test]
    fn a_compact_rotation_summary_carries_the_performer() {
        crate::on_rc_thread(a_compact_rotation_summary_carries_the_performer_body);
    }

    /// A summary that could read only the newest of the earlier turns says
    /// so in the note.
    async fn rotate_compact_says_when_the_summary_read_only_part_body() {
        let f = rotation_fixture_slotted(true, &["model", "distill"]).await;
        seed_story(&f, 6);
        f.d.kernel_db().lock().set_context_env(f.seat, "KJ_DISTILL_INPUT_BYTES", "1800").unwrap();
        let sent = recording_mock(&f).await;
        let rotated = f.d.dispatch(
            &[s("context"), s("rotate"), s("--compact"), s("--keep"), s("1")],
            &rotation_caller(f.seat, f.banto),
        ).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let prompt = serde_json::to_string(&sent.lock()[0]).unwrap();
        assert!(!prompt.contains("\"U0\"") && !prompt.contains("U0\\n"), "the bound left the oldest turn out: {prompt}");
        let blocks = f.d.block_store().block_snapshots(successor_of(&rotated)).unwrap();
        let note = blocks.iter().find(|b| b.content.starts_with("Rotated from")).unwrap();
        assert!(note.content.contains("oldest") && note.content.contains("KJ_DISTILL_INPUT_BYTES"), "{}", note.content);
    }

    #[test]
    fn rotate_compact_says_when_the_summary_read_only_part() {
        crate::on_rc_thread(rotate_compact_says_when_the_summary_read_only_part_body);
    }

    /// Only the performer rotating itself or the lineage root may rotate;
    /// a refusal creates nothing. An archived context cannot be rotated.
    async fn rotate_authority_and_liveness_body() {
        let f = rotation_fixture().await;
        let count = || f.d.kernel_db().lock().list_documents().unwrap().len();
        let before = count();
        let refused = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &rotation_caller(f.root, f.coder)).await;
        assert!(!refused.is_ok(), "coder neither plays the seat nor roots it");
        assert!(refused.message().contains("lineage root"), "{}", refused.message());
        assert_eq!(count(), before, "a refusal creates nothing");
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());

        let by_root = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &rotation_caller(f.root, f.amy)).await;
        assert!(by_root.is_ok(), "the lineage root may rotate: {}", by_root.message());

        // The rotation archived the old seat, so rotating it again refuses.
        let archived = f.d.dispatch(&[s("context"), s("rotate"), f.seat.to_hex()], &rotation_caller(f.root, f.amy)).await;
        assert!(!archived.is_ok() && archived.message().contains("archived"), "{}", archived.message());
    }

    /// Whether `ctx` has a recorded run of the `archive` rc lifecycle.
    fn archive_lifecycle_ran(d: &crate::kj::KjDispatcher, ctx: ContextId) -> bool {
        let db = d.kernel_db().lock();
        approval_ledger::rc_runs::list_runs(db.conn_for_ledger())
            .unwrap()
            .into_iter()
            .any(|r| r.context_id == ctx.as_bytes().to_vec() && r.verb == crate::rc::VERB_ARCHIVE)
    }

    /// Install an `archive` script in the rc directory of `ctx`'s performer.
    async fn install_archive_script(d: &crate::kj::KjDispatcher, ctx: ContextId, body: &str) {
        let dir = {
            let db = d.kernel_db().lock();
            let performer = db.get_context(ctx).unwrap().unwrap().performer.expect("an archive script runs for a performed context");
            db.get_character(performer).unwrap().unwrap().rc_dir.expect("the performer names an rc directory")
        };
        install_rc_script_file(d, &format!("/config/rc/{dir}/archive/S10-test.kai"), body).await;
    }

    /// Rotation archives the predecessor through its `archive` lifecycle.
    async fn rotate_runs_the_predecessor_s_archive_lifecycle_body() {
        let f = rotation_fixture().await;
        install_archive_script(&f.d, f.seat, "true").await;
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        assert!(archive_lifecycle_ran(&f.d, f.seat), "the predecessor's archive lifecycle ran");
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());
    }

    /// A root context rotates too: a parentless successor, and the root
    /// character's console is the successor.
    async fn rotate_a_root_context_body() {
        let f = rotation_fixture().await;
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("amy")], &rotation_caller(f.root, f.amy)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let db = f.d.kernel_db().lock();
        let successor = db.get_character(f.amy).unwrap().unwrap().root_ctx.unwrap();
        assert_ne!(successor, f.root);
        let row = db.get_context(successor).unwrap().unwrap();
        assert_eq!((row.forked_from, row.label.as_deref(), row.performer), (None, Some("amy"), Some(f.amy)));
        assert!(db.get_context(f.root).unwrap().unwrap().is_archived(), "the old root context is archived");
        assert_eq!(db.senpai_of(f.root).unwrap(), Some(successor), "the archived root answers to its successor");
    }

    /// A successor with no loadout does not take over: the predecessor keeps
    /// its label and seat and stays live, the successor is archived, and the
    /// error names the successor.
    async fn rotate_without_a_successor_loadout_leaves_the_predecessor_live_body() {
        let f = rotation_fixture_persisting_bindings(false).await;
        let refused = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(!refused.is_ok() && refused.message().contains("no loadout"), "{}", refused.message());
        let successor = the_one_successor(&f);
        assert!(refused.message().contains(&format!("archived the successor {successor}")), "{}", refused.message());
        let db = f.d.kernel_db().lock();
        let seat = db.get_context(f.seat).unwrap().unwrap();
        assert!(seat.archived_at.is_none() && seat.promoted_at.is_some());
        assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
        assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the successor is archived");
    }

    /// A binding step that grants tools but loads none (a live
    /// `S10-binding.kai` that predates `kj tool load`, or a failed load line).
    const BIND_WITHOUT_LOADS: &str = "kj binding allow \"builtin.tool_search\"\n";

    /// A rotation fixture whose kernel runs the builtin servers, so bound tools resolve.
    async fn rotation_fixture_with_builtins() -> RotationFixture {
        let f = rotation_fixture().await;
        f.d.kernel()
            .register_builtin_mcp_servers(f.d.block_store().clone(), f.d.kernel().file_cache().clone(), None, f.d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        f
    }

    /// A successor bound to tools with none loaded would refuse every turn, so
    /// rotation does not take over: the predecessor stays live.
    async fn rotate_refuses_a_successor_bound_with_nothing_loaded_body() {
        let f = rotation_fixture_with_builtins().await;
        install_rc_script_file(&f.d, "/config/rc/kohai/create/S10-binding.kai", BIND_WITHOUT_LOADS).await;
        let refused = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("none loaded") && refused.message().contains("stays live"), "{}", refused.message());
        let seat = f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap();
        assert!(seat.archived_at.is_none(), "the predecessor stays live");
    }

    #[test]
    fn rotate_refuses_a_successor_bound_with_nothing_loaded() {
        crate::on_rc_thread(rotate_refuses_a_successor_bound_with_nothing_loaded_body);
    }

    /// Create keeps the context but says it is bound to tools with none
    /// loaded, and how to load them.
    async fn create_warns_when_the_binding_loaded_nothing_body() {
        let f = rotation_fixture_with_builtins().await;
        install_rc_script_file(&f.d, "/config/rc/kohai/create/S10-binding.kai", BIND_WITHOUT_LOADS).await;
        let result = f.d.dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("fresh")], &rotation_caller(f.seat, f.banto)).await;
        assert!(result.is_ok(), "create still succeeds: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("WARNING") && msg.contains("none loaded") && msg.contains("kj tool load"), "{msg}");
    }

    #[test]
    fn create_warns_when_the_binding_loaded_nothing() {
        crate::on_rc_thread(create_warns_when_the_binding_loaded_nothing_body);
    }

    /// The shipped create lifecycle loads its tools, so neither verb complains.
    async fn create_with_the_shipped_loads_does_not_warn_body() {
        let f = rotation_fixture_with_builtins().await;
        let result = f.d.dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("fresh")], &rotation_caller(f.seat, f.banto)).await;
        assert!(result.is_ok() && !result.message().contains("WARNING"), "{}", result.message());
    }

    #[test]
    fn create_with_the_shipped_loads_does_not_warn() {
        crate::on_rc_thread(create_with_the_shipped_loads_does_not_warn_body);
    }

    #[tokio::test]
    async fn cancelled_rotation_archives_successor_without_replacing_predecessor() {
        let f = rotation_fixture().await;
        let caller = rotation_caller(f.seat, f.banto);
        caller.cancel.cancel();

        let result = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;

        assert!(!result.is_ok(), "cancelled rotation must report partial completion");
        assert!(result.message().contains("owner cancelled"), "{}", result.message());
        assert!(result.message().contains("stays live"), "{}", result.message());
        let db = f.d.kernel_db().lock();
        let predecessor = db.get_context(f.seat).unwrap().unwrap();
        assert!(predecessor.archived_at.is_none(), "the predecessor remains live");
        assert_eq!(db.resolve_context("banto").unwrap(), f.seat, "the predecessor keeps its label");
        drop(db);
        let successor = the_one_successor(&f);
        assert!(
            f.d.kernel_db().lock().get_context(successor).unwrap().unwrap().is_archived(),
            "the successor row stays for diagnosis, archived"
        );
    }

    #[tokio::test]
    async fn rc_admission_fault_rotation_leaves_predecessor_live() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let f = rotation_fixture().await;
        let caller = rotation_caller(f.seat, f.banto);
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let result = f.d.dispatch(&[s("context"), s("rotate")], &caller).await;
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "rc admission fault must report a partial rotation");
        assert!(result.message().contains("stays live"), "{}", result.message());
        let db = f.d.kernel_db().lock();
        assert!(db.get_context(f.seat).unwrap().unwrap().archived_at.is_none());
        assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
    }

    /// A root console's rotation that fails before the commit archives its
    /// successor: that row has no senpai and no `root_ctx` naming it, so a
    /// live one could never be promoted or moved. The console stays.
    #[tokio::test]
    async fn rc_admission_fault_in_a_root_rotation_archives_the_successor() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let f = rotation_fixture().await;
        let caller = rotation_caller(f.root, f.amy);
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let result = f.d.dispatch(&[s("context"), s("rotate"), s("amy")], &caller).await;
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "{}", result.message());
        assert!(result.message().contains("archived the successor") && result.message().contains("stays live"), "{}", result.message());
        let db = f.d.kernel_db().lock();
        assert!(db.get_context(f.root).unwrap().unwrap().archived_at.is_none(), "the console stays live");
        assert_eq!(db.root_console(f.amy).unwrap(), Some(f.root));
        let strays: Vec<_> = db
            .list_all_contexts()
            .unwrap()
            .into_iter()
            .filter(|row| row.performer == Some(f.amy) && row.context_id != f.root)
            .collect();
        assert_eq!(strays.len(), 1, "the successor row exists for diagnosis");
        assert!(strays[0].archived_at.is_some(), "and it is archived, not live with no senpai");
    }

    /// A character's handoff log has no performer. Rotating it points
    /// `characters.handoff_ctx` at the successor and checks no loadout; its
    /// character or a live root may do it, nobody else; any other context
    /// with no performer refuses. A note to an archived log refuses.
    async fn rotating_a_handoff_log_repoints_the_pointer_body() {
        let f = rotation_fixture().await;
        let noted = f.d.dispatch(&[s("handoff"), s("note"), s("first note")], &rotation_caller(f.root, f.banto)).await;
        assert!(noted.is_ok(), "{}", noted.message());
        let log = f.d.kernel_db().lock().get_character(f.banto).unwrap().unwrap().handoff_ctx.expect("the note minted the log");
        assert_eq!(f.d.kernel_db().lock().context_character(log).unwrap(), None, "a handoff log has no performer");

        let stranger = f.d.dispatch(&[s("context"), s("rotate"), log.to_hex()], &rotation_caller(f.root, f.coder)).await;
        assert!(!stranger.is_ok() && stranger.message().contains("handoff log"), "{}", stranger.message());
        let bare = register_context(&f.d, Some("bare-no-context-character"), None, f.amy);
        let refused = f.d.dispatch(&[s("context"), s("rotate"), bare.to_hex()], &rotation_caller(f.root, f.banto)).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("has no performer") && refused.message().contains("handoff log"), "{}", refused.message());
        assert!(f.d.kernel_db().lock().get_context(bare).unwrap().unwrap().archived_at.is_none());

        let rotated = f.d.dispatch(&[s("context"), s("rotate"), log.to_hex()], &rotation_caller(f.root, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        {
            let db = f.d.kernel_db().lock();
            assert_eq!(db.get_character(f.banto).unwrap().unwrap().handoff_ctx, Some(successor), "the pointer moves to the successor");
            assert!(db.get_context(log).unwrap().unwrap().archived_at.is_some());
            assert_eq!(db.context_character(successor).unwrap(), None, "the successor has no performer either");
        }

        // A note to a log that is archived refuses.
        f.d.kernel_db().lock().archive_context(successor).unwrap();
        let late = f.d.dispatch(&[s("handoff"), s("note"), s("too late")], &rotation_caller(f.root, f.banto)).await;
        assert!(!late.is_ok() && late.message().contains("archived"), "{}", late.message());
    }

    #[test]
    fn rotating_a_handoff_log_repoints_the_pointer() {
        crate::on_rc_thread(rotating_a_handoff_log_repoints_the_pointer_body);
    }

    #[test]
    fn rotate_without_a_successor_loadout_leaves_the_predecessor_live() {
        crate::on_rc_thread(rotate_without_a_successor_loadout_leaves_the_predecessor_live_body);
    }

    /// The rotation's output ends with both full ids on one line, and the
    /// successor's `info` names the predecessor by the same full id, saying
    /// the rc scripts were not compared when the seat has no run record.
    async fn rotate_prints_the_full_ids_and_info_names_the_predecessor_body() {
        let f = rotation_fixture().await;
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let successor = successor_of(&rotated);
        let msg = rotated.message();
        assert_eq!(msg.matches(&f.seat.to_hex()).count(), 1, "predecessor full id once: {msg}");
        assert_eq!(msg.matches(&successor.to_hex()).count(), 1, "successor full id once: {msg}");
        assert!(msg.contains("is now archived"), "{msg}");
        assert!(msg.contains(&format!("Successor: {}", successor.to_hex())), "{msg}");
        let info = f.d.dispatch(&[s("context"), s("info"), successor.to_hex()], &rotation_caller(successor, f.banto)).await;
        assert!(info.is_ok(), "{}", info.message());
        assert!(info.message().contains(&format!("(full {})", f.seat.to_hex())), "{}", info.message());
        assert!(info.message().contains("Rc changes since the predecessor: not compared (no run record)"), "{}", info.message());
    }

    #[test]
    fn rotate_prints_the_full_ids_and_info_names_the_predecessor() {
        crate::on_rc_thread(rotate_prints_the_full_ids_and_info_names_the_predecessor_body);
    }

    #[test]
    fn rotate_carries_the_seat_to_its_successor() {
        crate::on_rc_thread(rotate_carries_the_seat_to_its_successor_body);
    }

    /// Rotation reads the character's `model` and `distill` slots fresh; the
    /// predecessor keeps what it was created with.
    async fn rotate_picks_up_a_changed_character_model_body() {
        let f = rotation_fixture().await;
        {
            let db = f.d.kernel_db().lock();
            db.seed_test_slot_entries(f.banto, &[]).unwrap();
            let mock = db.get_backend_by_name("mock").unwrap().unwrap();
            db.set_character_model(&crate::kernel_db::CharacterModelRow {
                principal_id: f.banto, backend_id: mock.backend_id, model: s("mock-banto-model"), max_tokens: Some(512),
                temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, replay_phase: None,
            }).unwrap();
        }
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("{rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        let db = f.d.kernel_db().lock();
        assert_eq!(db.context_slot(f.seat, "model").unwrap().unwrap().model, "mock-banto", "the seat keeps its slots");
        assert_eq!(db.context_slot(successor, "model").unwrap().unwrap().model, "mock-banto-model");
        assert_eq!(db.context_slot(successor, "distill").unwrap().unwrap().model, "mock-banto-model");
    }

    #[test]
    fn rotate_picks_up_a_changed_character_model() {
        crate::on_rc_thread(rotate_picks_up_a_changed_character_model_body);
    }

    #[test]
    fn rotate_authority_and_liveness() {
        crate::on_rc_thread(rotate_authority_and_liveness_body);
    }

    /// An rc lifecycle rotates the context whose lifecycle it is, and no
    /// other: a context's performer may rotate it, and a lifecycle has no
    /// more power than its context. The beat's `rotate` rc runs as the
    /// system principal, so this is the only way a clock rotates a seat.
    #[test]
    fn a_lifecycle_rotates_its_own_context_and_no_other() {
        crate::on_rc_thread(a_lifecycle_rotates_its_own_context_and_no_other_body);
    }

    async fn a_lifecycle_rotates_its_own_context_and_no_other_body() {
        let f = rotation_fixture().await;
        let system = PrincipalId::system();
        let lifecycle_of = |seat: ContextId| crate::kj::KjCaller {
            rc_depth: 1, ..rotation_caller(seat, system)
        };

        // Another seat's lifecycle may not rotate banto.
        let stranger = register_context(&f.d, Some("stranger"), None, f.amy);
        let refused = f.d.dispatch(&[s("context"), s("rotate"), s("banto")], &lifecycle_of(stranger)).await;
        assert!(!refused.is_ok(), "a lifecycle may not rotate another context");
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_none());

        // Its own lifecycle may.
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &lifecycle_of(f.seat)).await;
        assert!(rotated.is_ok(), "a lifecycle rotates its own context: {}", rotated.message());
        assert!(f.d.kernel_db().lock().get_context(f.seat).unwrap().unwrap().archived_at.is_some());
    }

    /// Rotation hands the predecessor's beat attachments to the successor:
    /// the successor inherits the persisted attachment row and receives a live
    /// `BeatCommand::Attach` on the scheduler after the predecessor detaches,
    /// and the archived predecessor's persisted attachment row is removed.
    #[test]
    fn rotation_copies_the_beat_attachment_to_the_successor() {
        crate::on_rc_thread(rotation_copies_the_beat_attachment_to_the_successor_body);
    }

    async fn rotation_copies_the_beat_attachment_to_the_successor_body() {
        use crate::hyoushigi::{BeatCommand, BeatRequest, Cadence};
        use crate::kernel_db::{PersistedAttachment, PersistedTrack};

        let f = rotation_fixture().await;
        let (tx, mut ingress) = tokio::sync::mpsc::unbounded_channel::<BeatRequest>();
        assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
        let (cmd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
        tokio::spawn(async move {
            while let Some(req) = ingress.recv().await {
                match req {
                    BeatRequest::Command { command, reply } => {
                        let _ = cmd_tx.send(command);
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(None));
                        }
                    }
                    BeatRequest::Snapshot { reply } => {
                        let _ = reply.send(Vec::new());
                    }
                    BeatRequest::CommitCapture { reply, .. } => {
                        let _ = reply.send(Err("beat stub: no tracks".into()));
                    }
                    BeatRequest::ClockEstimate { .. } => {}
                }
            }
        });

        {
            let db = f.d.kernel_db().lock();
            db.upsert_track(&PersistedTrack {
                track_id: s("kaiten"), period_ms: 1000, beats_per_phrase: 32,
                playhead_tick: None, playing: false, score_context_id: None, clock_kind: s("system"),
            }).unwrap();
            db.upsert_attachment(&PersistedAttachment {
                track_id: s("kaiten"), context_id: f.seat, wakeup_every: 3600,
                rotate_every_phrases: Some(2700), ooda_armed: true,
            }).unwrap();
        }
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

        {
            let db = f.d.kernel_db().lock();
            let copied = db.list_attachments_for_context(successor).unwrap();
            assert_eq!(copied.len(), 1, "the successor joins the predecessor's track: {copied:?}");
            assert_eq!(copied[0].track_id, "kaiten");
            assert_eq!(copied[0].wakeup_every, 3600);
            assert_eq!(copied[0].rotate_every_phrases, Some(2700));
            assert!(copied[0].ooda_armed);
            assert_eq!(
                db.list_attachments_for_context(f.seat).unwrap().len(),
                0,
                "the archived predecessor drops its persisted attachment row"
            );
        }

        // Let the stub task forward all queued BeatCommands.
        tokio::task::yield_now().await;
        let mut cmds = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            cmds.push(cmd);
        }
        let detach_idx = cmds.iter().position(|c| matches!(
            c,
            BeatCommand::Detach { track, context_id }
                if track.as_str() == "kaiten" && *context_id == f.seat
        ));
        let attach_idx = cmds.iter().position(|c| matches!(
            c,
            BeatCommand::Attach { track, context_id, .. }
                if track.as_str() == "kaiten" && *context_id == successor
        ));
        assert!(
            detach_idx.is_some() && attach_idx.is_some() && detach_idx.unwrap() < attach_idx.unwrap(),
            "expected Detach(kaiten, predecessor) before Attach(kaiten, successor), got: {cmds:?}"
        );
        let BeatCommand::Attach { attachment, policy, .. } = &cmds[attach_idx.unwrap()] else {
            unreachable!()
        };
        assert_eq!(attachment.wakeup, Cadence::new(3600));
        assert_eq!(attachment.rotate, Some(Cadence::new(2700)));
        assert!(attachment.ooda_armed);
        assert_eq!(policy.period, std::time::Duration::from_millis(1000));
        assert_eq!(policy.beats_per_phrase, 32);
    }

    /// Own the kernel's beat ingress with a stub that forwards each command.
    /// With `answer` false it keeps every reply open and answers none, as a
    /// stuck scheduler would.
    fn wire_beat_stub(f: &RotationFixture, answer: bool) -> tokio::sync::mpsc::UnboundedReceiver<crate::hyoushigi::BeatCommand> {
        use crate::hyoushigi::{BeatCommand, BeatRequest};
        let (tx, mut ingress) = tokio::sync::mpsc::unbounded_channel::<BeatRequest>();
        assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
        let (cmd_tx, rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            while let Some(req) = ingress.recv().await {
                if let BeatRequest::Command { command, reply } = req {
                    let _ = cmd_tx.send(command);
                    match reply {
                        Some(reply) if answer => { let _ = reply.send(Ok(None)); }
                        Some(reply) => unanswered.push(reply),
                        None => {}
                    }
                }
            }
        });
        rx
    }

    /// Put the fixture's seat on track `kaiten`.
    fn seat_on_kaiten(f: &RotationFixture) {
        use crate::kernel_db::{PersistedAttachment, PersistedTrack};
        let db = f.d.kernel_db().lock();
        db.upsert_track(&PersistedTrack {
            track_id: s("kaiten"), period_ms: 1000, beats_per_phrase: 32,
            playhead_tick: None, playing: false, score_context_id: None, clock_kind: s("system"),
        }).unwrap();
        db.upsert_attachment(&PersistedAttachment {
            track_id: s("kaiten"), context_id: f.seat, wakeup_every: 3600,
            rotate_every_phrases: None, ooda_armed: true,
        }).unwrap();
    }

    /// Refuse every insert into `table` until [`allow_every_write`].
    fn deny_inserts_into(f: &RotationFixture, table: &'static str) {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name } if table_name == table => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
    }

    fn allow_every_write(f: &RotationFixture) {
        use rusqlite::hooks::{AuthContext, Authorization};
        f.d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
    }

    /// The beat commands the stub forwarded so far.
    async fn forwarded(rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::hyoushigi::BeatCommand>) -> Vec<crate::hyoushigi::BeatCommand> {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let mut cmds = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            cmds.push(cmd);
        }
        cmds
    }

    /// The live contexts banto performs other than the seat.
    fn live_strays(f: &RotationFixture) -> Vec<ContextId> {
        f.d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
            .filter(|row| row.performer == Some(f.banto) && row.context_id != f.seat && !row.is_archived())
            .map(|row| row.context_id)
            .collect()
    }

    /// The successor of the fixture's seat a rotation inserted, live or not.
    fn the_one_successor(f: &RotationFixture) -> ContextId {
        let rows: Vec<ContextId> = f.d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
            .filter(|row| row.performer == Some(f.banto) && row.context_id != f.seat)
            .map(|row| row.context_id)
            .collect();
        assert_eq!(rows.len(), 1, "one successor row: {rows:?}");
        rows[0]
    }

    /// A rotation whose successor's create lifecycle fails after the
    /// predecessor left its track puts the predecessor back on it, after
    /// the detach, and archives the successor.
    ///
    /// Falsified by an abandon that does not attach the predecessor again.
    #[test]
    fn a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again() {
        crate::on_rc_thread(a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again_body);
    }

    async fn a_rotation_that_fails_after_the_detach_attaches_the_predecessor_again_body() {
        use crate::hyoushigi::BeatCommand;
        let f = rotation_fixture().await;
        let mut rx = wire_beat_stub(&f, true);
        seat_on_kaiten(&f);
        deny_inserts_into(&f, "rc_runs");
        let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        allow_every_write(&f);
        assert!(!result.is_ok(), "{}", result.message());
        assert!(result.message().contains("archived the successor") && result.message().contains("stays live"), "{}", result.message());

        let cmds = forwarded(&mut rx).await;
        let seat_cmds: Vec<&BeatCommand> = cmds.iter().filter(|c| matches!(c,
            BeatCommand::Detach { context_id, .. } | BeatCommand::Attach { context_id, .. } if *context_id == f.seat
        )).collect();
        assert!(
            matches!(seat_cmds[..], [BeatCommand::Detach { .. }, BeatCommand::Attach { track, .. }] if track.as_str() == "kaiten"),
            "the predecessor leaves kaiten, then joins it again: {cmds:?}"
        );
        let db = f.d.kernel_db().lock();
        assert!(db.get_context(f.seat).unwrap().unwrap().archived_at.is_none(), "the predecessor stays live");
        assert_eq!(db.list_attachments_for_context(f.seat).unwrap().len(), 1, "the predecessor keeps its attachment row");
    }

    /// A detach the scheduler never answers stops the rotation within the
    /// detach timeout, and the abandon attaches the predecessor again.
    #[test]
    fn an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again() {
        crate::on_rc_thread(an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again_body);
    }

    async fn an_unanswered_detach_stops_the_rotation_and_attaches_the_predecessor_again_body() {
        use crate::hyoushigi::BeatCommand;
        let f = rotation_fixture().await;
        let mut rx = wire_beat_stub(&f, false);
        seat_on_kaiten(&f);
        let started = std::time::Instant::now();
        let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(started.elapsed() < super::ROTATION_DETACH_TIMEOUT * 4, "the rotation waited {:?}", started.elapsed());
        assert!(!result.is_ok() && result.message().contains("did not answer the detach"), "{}", result.message());
        assert!(result.message().contains("ran no lifecycle"), "{}", result.message());
        let cmds = forwarded(&mut rx).await;
        assert!(
            matches!(cmds.last(), Some(BeatCommand::Attach { context_id, .. }) if *context_id == f.seat),
            "the predecessor is attached again: {cmds:?}"
        );
        assert!(live_strays(&f).is_empty(), "no live successor is left");
    }

    /// The emitted help for `kj context rotate` says what the commit does to
    /// kohai: live ones follow the successor.
    #[test]
    fn rotate_help_says_live_kohai_follow_the_successor() {
        crate::on_rc_thread(rotate_help_says_live_kohai_follow_the_successor_body);
    }

    async fn rotate_help_says_live_kohai_follow_the_successor_body() {
        let f = rotation_fixture().await;
        let help = f.d.dispatch(&[s("context"), s("rotate"), s("--help")], &rotation_caller(f.seat, f.banto)).await;
        assert!(help.is_ok(), "{}", help.message());
        let text = help.message().split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains("live kohai then answer to the successor"), "{text}");
        assert!(!text.contains("moves no context"), "{text}");
    }

    /// The beat scheduler detaches a context at its rotate horizon, then runs
    /// the `rotate` lifecycle. When the verb ends and the context is still
    /// live with no rotation to settle, it goes back on its tracks; a
    /// context the rotation archived does not.
    ///
    /// Falsified by an `attach_after_rotate_verb` that attaches nothing.
    #[test]
    fn a_rotate_verb_that_ends_without_rotating_attaches_the_context_again() {
        crate::on_rc_thread(a_rotate_verb_that_ends_without_rotating_attaches_the_context_again_body);
    }

    async fn a_rotate_verb_that_ends_without_rotating_attaches_the_context_again_body() {
        use crate::hyoushigi::BeatCommand;
        let f = rotation_fixture().await;
        let mut rx = wire_beat_stub(&f, true);
        seat_on_kaiten(&f);
        // The rotation fails before it creates anything, so it never detaches
        // the predecessor itself: only the scheduler did.
        deny_inserts_into(&f, "context_rotations");
        let failed = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        allow_every_write(&f);
        assert!(!failed.is_ok(), "{}", failed.message());
        forwarded(&mut rx).await;

        f.d.attach_after_rotate_verb(f.seat);
        let cmds = forwarded(&mut rx).await;
        assert!(
            matches!(&cmds[..], [BeatCommand::Attach { track, context_id, .. }] if track.as_str() == "kaiten" && *context_id == f.seat),
            "the live context is attached to the track the scheduler took it from: {cmds:?}"
        );

        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        forwarded(&mut rx).await;
        f.d.attach_after_rotate_verb(f.seat);
        let cmds = forwarded(&mut rx).await;
        assert!(cmds.is_empty(), "an archived predecessor stays off its tracks: {cmds:?}");
    }

    /// A scheduler that refuses one of the predecessor's detaches leaves it on
    /// that track. The abandon attaches it again only to the tracks it left.
    ///
    /// Falsified by an abandon that attaches every track its rows name.
    #[test]
    fn an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left() {
        crate::on_rc_thread(an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left_body);
    }

    async fn an_abandoned_rotation_attaches_the_predecessor_only_to_the_tracks_it_left_body() {
        use crate::hyoushigi::{BeatCommand, BeatRequest};
        use crate::kernel_db::{PersistedAttachment, PersistedTrack};
        let f = rotation_fixture().await;
        let (tx, mut ingress) = tokio::sync::mpsc::unbounded_channel::<BeatRequest>();
        assert!(f.d.kernel().set_beat_ingress(tx), "test owns the ingress");
        let (cmd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
        tokio::spawn(async move {
            while let Some(req) = ingress.recv().await {
                if let BeatRequest::Command { command, reply } = req {
                    let refused = matches!(&command, BeatCommand::Detach { track, .. } if track.as_str() == "bbb");
                    let _ = cmd_tx.send(command);
                    if let Some(reply) = reply {
                        let _ = reply.send(if refused { Err("busy".into()) } else { Ok(None) });
                    }
                }
            }
        });
        {
            let db = f.d.kernel_db().lock();
            for track in ["aaa", "bbb"] {
                db.upsert_track(&PersistedTrack {
                    track_id: s(track), period_ms: 1000, beats_per_phrase: 32,
                    playhead_tick: None, playing: false, score_context_id: None, clock_kind: s("system"),
                }).unwrap();
                db.upsert_attachment(&PersistedAttachment {
                    track_id: s(track), context_id: f.seat, wakeup_every: 3600,
                    rotate_every_phrases: None, ooda_armed: true,
                }).unwrap();
            }
        }
        let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(!result.is_ok() && result.message().contains("refused to detach"), "{}", result.message());

        let cmds = forwarded(&mut rx).await;
        let tracks_of = |want_attach: bool| -> std::collections::BTreeSet<String> {
            cmds.iter().filter_map(|c| match c {
                BeatCommand::Attach { track, context_id, .. } if want_attach && *context_id == f.seat => Some(track.as_str().to_string()),
                BeatCommand::Detach { track, context_id } if !want_attach && *context_id == f.seat && track.as_str() != "bbb" => Some(track.as_str().to_string()),
                _ => None,
            }).collect()
        };
        assert_eq!(tracks_of(true), tracks_of(false), "the predecessor returns to the tracks the scheduler took it from, not to bbb: {cmds:?}");
    }

    /// A deferred rotation whose turn ends without settling it leaves its
    /// record. The next rotation of that context abandons the old one, so the
    /// old successor does not stay live beside the new one.
    ///
    /// Falsified by a rotation start that leaves the old record in place.
    #[test]
    fn a_rotation_abandons_the_unsettled_rotation_before_it() {
        crate::on_rc_thread(a_rotation_abandons_the_unsettled_rotation_before_it_body);
    }

    async fn a_rotation_abandons_the_unsettled_rotation_before_it_body() {
        let f = rotation_fixture().await;
        let lease = f.d.kernel().turns().begin(f.seat);
        f.d.kernel().turns().open_ingress(f.seat, lease.id(), lease.interrupt());
        let deferred = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(deferred.is_ok() && deferred.message().contains("under way"), "{}", deferred.message());
        let first = the_one_successor(&f);
        f.d.kernel().turns().close_ingress(f.seat, lease.id());
        drop(lease);
        assert_eq!(f.d.kernel_db().lock().unfinished_rotations().unwrap(), vec![(f.seat, first)]);

        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let db = f.d.kernel_db().lock();
        assert!(db.get_context(first).unwrap().unwrap().is_archived(), "the unsettled rotation's successor is archived");
        assert!(db.unfinished_rotations().unwrap().is_empty(), "no record of a rotation is left");
        drop(db);
        let log = f.d.block_store().block_snapshots(f.seat).unwrap();
        assert!(
            log.iter().any(|b| b.content.contains("was never settled")),
            "the predecessor's log says the earlier rotation was abandoned"
        );
    }

    /// A rotation that stops before its commit leaves no live successor:
    /// the successor is archived with its blocks, its copied watches go
    /// inert, its copied attachment row is deleted, and nothing records the
    /// rotation as unfinished.
    ///
    /// Falsified by an abandon that leaves the successor live.
    #[test]
    fn a_rotation_that_stops_before_its_commit_leaves_no_live_successor() {
        crate::on_rc_thread(a_rotation_that_stops_before_its_commit_leaves_no_live_successor_body);
    }

    async fn a_rotation_that_stops_before_its_commit_leaves_no_live_successor_body() {
        let f = rotation_fixture().await;
        seat_on_kaiten(&f);
        {
            let db = f.d.kernel_db().lock();
            db.add_path_watch(f.seat, "/w/a", "/h/a", f.banto).unwrap();
        }
        deny_inserts_into(&f, "rc_runs");
        let result = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        allow_every_write(&f);
        assert!(!result.is_ok(), "{}", result.message());
        assert!(live_strays(&f).is_empty(), "the successor is not left live: {}", result.message());
        let successor = the_one_successor(&f);
        let db = f.d.kernel_db().lock();
        db.record_path_event("/h/a", true, 5_000, true).unwrap();
        assert!(db.pending_watches(successor).unwrap().is_empty(), "the successor's copied watch is inert");
        assert!(db.list_attachments_for_context(successor).unwrap().is_empty(), "the successor's copied attachment row is gone");
        assert!(db.unfinished_rotations().unwrap().is_empty(), "the abandon deletes the rotation's record");
        assert_eq!(db.resolve_context("banto").unwrap(), f.seat);
    }

    /// A `--migrate` rotation whose rows cannot be written deletes the
    /// conversation it copied, so no document is left that no context owns.
    ///
    /// Falsified by returning from the failed insert without the delete.
    #[test]
    fn a_migrate_rotation_whose_rows_fail_leaves_no_document() {
        crate::on_rc_thread(a_migrate_rotation_whose_rows_fail_leaves_no_document_body);
    }

    async fn a_migrate_rotation_whose_rows_fail_leaves_no_document_body() {
        let f = rotation_fixture().await;
        seed_story(&f, 2);
        let docs = f.d.kernel_db().lock().list_documents().unwrap().len();
        let resident = f.d.block_store().list_ids().len();
        deny_inserts_into(&f, "context_rotations");
        let result = f.d.dispatch(&[s("context"), s("rotate"), s("--migrate")], &rotation_caller(f.seat, f.banto)).await;
        allow_every_write(&f);
        assert!(!result.is_ok() && result.message().contains("stays live"), "{}", result.message());
        assert!(result.message().contains("deleted the copied conversation"), "{}", result.message());
        assert_eq!(f.d.kernel_db().lock().list_documents().unwrap().len(), docs, "no stored document is left");
        assert_eq!(f.d.block_store().list_ids().len(), resident, "no resident document is left");
    }

    /// A rotation the kernel stopped in the middle of is recorded, and the
    /// kernel's start abandons it: the successor is archived, and the
    /// predecessor stays live with a notice in its log.
    ///
    /// Falsified by a start that does not read `context_rotations`.
    #[test]
    fn the_kernel_start_abandons_a_rotation_that_never_committed() {
        crate::on_rc_thread(the_kernel_start_abandons_a_rotation_that_never_committed_body);
    }

    async fn the_kernel_start_abandons_a_rotation_that_never_committed_body() {
        let f = rotation_fixture().await;
        let successor = register_context(&f.d, None, Some(f.root), f.amy);
        {
            let db = f.d.kernel_db().lock();
            db.update_performer(successor, Some(f.banto)).unwrap();
            db.record_rotation_start(f.seat, successor).unwrap();
        }
        f.d.ensure_root_contexts(PrincipalId::system()).await.unwrap();
        let db = f.d.kernel_db().lock();
        assert!(db.get_context(successor).unwrap().unwrap().is_archived(), "the start archives the successor");
        assert!(!db.get_context(f.seat).unwrap().unwrap().is_archived(), "the predecessor stays live");
        assert!(db.unfinished_rotations().unwrap().is_empty());
        drop(db);
        let notice = f.d.block_store().block_snapshots(f.seat).unwrap().pop().unwrap();
        assert!(notice.content.contains("did not finish") && notice.content.contains(&successor.to_string()), "{}", notice.content);
    }

    /// Rotation carries the control list to the successor, in order, with
    /// layers, and the predecessor keeps its own.
    ///
    /// Falsified by a rotation that does not copy the list.
    #[test]
    fn rotation_copies_the_control_list_to_the_successor() {
        crate::on_rc_thread(rotation_copies_the_control_list_to_the_successor_body);
    }

    async fn rotation_copies_the_control_list_to_the_successor_body() {
        use gogi_proto::control::{Control, ControlOp};
        let f = rotation_fixture().await;
        let vector = |c: char| gogi_proto::ContentId::parse(format!("blake3:{}", c.to_string().repeat(64))).unwrap();
        let items = vec![
            Control { vector: vector('a'), op: ControlOp::Ablate, strength: 1.0, layers: Some([(12, 1.0), (3, 0.5)].into()) },
            Control { vector: vector('b'), op: ControlOp::Add, strength: -2.0, layers: None },
        ];
        {
            let db = f.d.kernel_db().lock();
            for item in &items {
                db.add_context_control(f.seat, item).unwrap();
            }
        }
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        let db = f.d.kernel_db().lock();
        assert_eq!(db.list_context_controls(successor).unwrap(), items);
        assert_eq!(db.list_context_controls(f.seat).unwrap(), items);
    }

    /// Rotation gives the successor a fresh copy of each watch: the same
    /// target, no waiting changes. The predecessor's rows are archived with
    /// it, so a change after the rotation reaches only the successor.
    #[test]
    fn rotation_restarts_watches_on_the_successor() {
        crate::on_rc_thread(rotation_restarts_watches_on_the_successor_body);
    }

    async fn rotation_restarts_watches_on_the_successor_body() {
        let f = rotation_fixture().await;
        {
            let db = f.d.kernel_db().lock();
            db.add_path_watch(f.seat, "/w/a", "/h/a", f.banto).unwrap();
            db.record_path_event("/h/a", true, 1, true).unwrap();
        }
        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

        let db = f.d.kernel_db().lock();
        let copied = db.list_watches(successor).unwrap();
        assert_eq!(copied.len(), 1, "the successor watches what the predecessor did");
        assert_eq!((copied[0].target.as_str(), copied[0].changes), ("/w/a", 0), "with a fresh status");
        db.record_path_event("/h/a", true, 5_000, true).unwrap();
        assert_eq!(db.pending_watches(successor).unwrap().len(), 1);
        assert_eq!(db.list_watches(f.seat).unwrap()[0].changes, 1, "the archived predecessor's watch is inert");
    }

    /// The successor keeps the predecessor's senpai and inherits all live
    /// kohai. Archived kohai stay pointing at the archived predecessor and are
    /// not listed by `list_kohai`.
    async fn rotate_keeps_the_senpai_and_reparents_live_kohai_body() {
        let f = rotation_fixture().await;
        let lane = register_context(&f.d, Some("seat-lane"), Some(f.seat), f.amy);
        let old_lane = register_context(&f.d, Some("seat-old-lane"), Some(f.seat), f.amy);
        {
            let db = f.d.kernel_db().lock();
            db.update_performer(lane, Some(f.coder)).unwrap();
            db.update_performer(old_lane, Some(f.coder)).unwrap();
            db.archive_context(old_lane).unwrap();
        }
        let senpai = |ctx: ContextId| f.d.kernel_db().lock().senpai_of(ctx).unwrap();
        let seat_senpai = senpai(f.seat);
        assert_eq!(senpai(lane), Some(f.seat));

        let rotated = f.d.dispatch(&[s("context"), s("rotate")], &rotation_caller(f.seat, f.banto)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let KjResult::Ok { data: Some(data), .. } = &rotated else { panic!("rotate returns ids: {rotated:?}") };
        let successor = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();

        assert_eq!(senpai(successor), seat_senpai, "the successor answers to the predecessor's senpai");
        assert_eq!(senpai(lane), Some(successor), "live kohai follow the rotated senpai");
        assert_eq!(senpai(old_lane), Some(f.seat), "archived kohai stay on the archived predecessor");
        let db = f.d.kernel_db().lock();
        assert_eq!(
            db.list_kohai(successor).unwrap().into_iter().map(|row| row.context_id).collect::<Vec<_>>(),
            vec![lane],
            "the successor inherits live kohai"
        );
        assert!(db.list_kohai(f.seat).unwrap().is_empty(), "the archived predecessor has no live kohai left");
        assert_eq!(
            db.route_review(crate::kernel_db::ReviewQuery::ask(lane, f.coder)).unwrap().reviewer(),
            f.banto,
            "and their asks reach the same character through the successor"
        );
    }

    /// A rotated root console has no senpai, becomes the root character's
    /// console at the commit, and reparents live seats under the old console
    /// to the successor.
    async fn rotate_a_root_moves_its_console_and_reparents_live_kohai_body() {
        let f = rotation_fixture().await;
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("amy")], &rotation_caller(f.root, f.amy)).await;
        assert!(rotated.is_ok(), "{}", rotated.message());
        let db = f.d.kernel_db().lock();
        let successor = db.get_character(f.amy).unwrap().unwrap().root_ctx.unwrap();
        assert_ne!(successor, f.root);
        assert_eq!(db.root_console(f.amy).unwrap(), Some(successor));
        assert_eq!(db.senpai_of(successor).unwrap(), None);
        assert_eq!(db.senpai_of(f.seat).unwrap(), Some(successor), "live seats follow the rotated root console");
        assert_eq!(
            db.list_kohai(successor).unwrap().into_iter().map(|row| row.context_id).collect::<Vec<_>>(),
            vec![f.seat],
            "the rotated root console inherits its live seats"
        );
        assert!(db.list_kohai(f.root).unwrap().is_empty(), "the archived console has no live seats left");
        assert_eq!(db.lineage_root(f.seat).unwrap(), f.amy);
    }

    #[test]
    fn rotate_keeps_the_senpai_and_reparents_live_kohai() {
        crate::on_rc_thread(rotate_keeps_the_senpai_and_reparents_live_kohai_body);
    }

    #[test]
    fn rotate_a_root_moves_its_console_and_reparents_live_kohai() {
        crate::on_rc_thread(rotate_a_root_moves_its_console_and_reparents_live_kohai_body);
    }

    #[test]
    fn rotate_a_root_context() {
        crate::on_rc_thread(rotate_a_root_context_body);
    }

    #[test]
    fn rotate_runs_the_predecessor_s_archive_lifecycle() {
        crate::on_rc_thread(rotate_runs_the_predecessor_s_archive_lifecycle_body);
    }

    // Creating through a shell re-enters kaish for rc; use the production rc stack.
    #[test]
    fn context_create_as_records_performer_and_loads_director_handoff() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(context_create_as_director_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn context_create_as_director_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let mut caller = test_caller();
        caller.context_id = None;
        let actor = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: actor,
            name: s("banto"),
            created_at: 1,
            retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: caller.principal_id, name: s("amy"), created_at: 1,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let parent = register_context(&d, Some("parent-operator"), None, caller.principal_id);
        d.kernel_db().lock().update_performer(parent, Some(caller.principal_id)).unwrap();
        d.kernel_db().lock().seed_test_root_console().unwrap();
        caller.context_id = Some(parent);
        let note = d.dispatch(
            &[s("handoff"), s("note"), s("--for"), s("banto"), s("remember-the-operator-task")],
            &caller,
        ).await;
        assert!(note.is_ok(), "{}", note.message());
        let shell = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
            &d,
            "create-operator",
            crate::runtime::context_shell::ShellIdentity {
                requester: caller.principal_id, performer: caller.principal_id, reviewer: None,
                context: parent, session: caller.session_id,
            },
            crate::runtime::context_shell::ShellPolicy::Rc(crate::rc::RcAuthority::for_test()), crate::runtime::context_shell::ShellCwd::Context,
            None,
            std::sync::Arc::new(crate::runtime::synthesis::NoopBlockSource),
        ).await.unwrap();
        let result = shell.execute_with_options(
            "kj context create banto --name operator --env 'KJ_CHARACTER=obsolete-name'",
            kaish_kernel::ExecuteOptions::default(),
        ).await.unwrap();
        assert!(result.ok(), "{result:?}");
        let context = {
            let db = d.kernel_db().lock();
            let id = db.resolve_context("operator").unwrap();
            let row = db.get_context(id).unwrap().unwrap();
            assert_eq!(row.created_by, caller.principal_id);
            assert_eq!(row.performer, Some(actor));
            id
        };
        let info = d.dispatch(&[s("context"), s("info"), s("operator")], &caller).await;
        let KjResult::Ok { data: Some(data), .. } = info else { panic!("context info data: {info:?}") };
        assert_eq!(data["performer_name"], "banto");
        let blocks = d.block_store().block_snapshots(context).unwrap();
        let instructions = crate::llm::extract_system_prompt_sections(&blocks).join("\n");
        assert!(instructions.contains("You are banto. Keep the Kaijutsu kernel healthy"), "{instructions}");
        assert!(!instructions.contains("obsolete-name"));
        assert!(!instructions.contains("remember-the-operator-task"));
        assert!(blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Notification
            && b.content.contains("remember-the-operator-task")), "handoff must be a notification");
        assert!(blocks.iter().filter(|b| b.role == kaijutsu_types::Role::System)
            .all(|b| b.id.principal_id == caller.principal_id), "rc authorship stays with requester");

        let mut confirmed = caller.clone();
        confirmed.confirmed = true;
        let retired = d.dispatch(&[s("character"), s("retire"), s("banto")], &confirmed).await;
        assert!(retired.is_ok(), "{}", retired.message());
        assert!(d.kernel_db().lock().get_context(context).unwrap().unwrap().archived_at.is_some());
    }

    // Creating a context of a character loads director handoff advice through rc,
    // which re-enters kaish many levels deep (see `context_create_as_records_
    // performer_and_loads_director_handoff` above); run it on the production
    // rc stack rather than the default 2 MiB test-thread stack.
    #[test]
    fn context_create_as_preserves_character_names_in_rc_and_handoff_advice() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(context_create_as_preserves_character_names_in_rc_and_handoff_advice_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn context_create_as_preserves_character_names_in_rc_and_handoff_advice_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let mut caller = test_caller();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: caller.principal_id, name: s("amy"), created_at: 1,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
        let root = register_context(&d, Some("amy"), None, caller.principal_id);
        d.kernel_db().lock().assign_test_review(root, Some(caller.principal_id), None).unwrap();
        caller.context_id = Some(root);
        for (index, name) in ["two words", "O'Brien", "null", "$literal", "1.0"].into_iter().enumerate() {
            let actor = PrincipalId::new();
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: actor, name: s(name), created_at: 1,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let note = d.dispatch(&[s("handoff"), s("note"), s("--for"), s(name), s("name-specific-history")], &caller).await;
            assert!(note.is_ok(), "{}", note.message());
            let label = format!("named-{index}");
            let create = d.dispatch(&[s("context"), s("create"), s(name), s("--name"), s(&label)], &caller).await;
            assert!(create.is_ok(), "{}", create.message());
            let id = d.kernel_db().lock().resolve_context(&label).unwrap();
            let blocks = d.block_store().block_snapshots(id).unwrap();
            // The arrival notification carries the performer's name verbatim.
            let card = format!("context: '{label}' ({name})");
            assert!(blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Notification && b.content.contains(&card)),
                "name={name}: no arrival card with {card:?}");
            let handoff = blocks.iter().find(|b| b.kind == kaijutsu_types::BlockKind::Notification
                && b.content.contains("name-specific-history")).expect("performer's handoff");
            // The advice is shown in backticks; the test runs the command inside them.
            let advice = handoff.content.lines().find(|line| line.trim_start().trim_start_matches('`').starts_with("kj handoff note"))
                .expect("handoff command").trim().trim_matches('`');
            let shell = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
                &d,
                "handoff-advice",
                crate::runtime::context_shell::ShellIdentity {
                    requester: caller.principal_id, performer: caller.principal_id, reviewer: None,
                    context: id, session: caller.session_id,
                },
                crate::runtime::context_shell::ShellPolicy::Rc(crate::rc::RcAuthority::for_test()), crate::runtime::context_shell::ShellCwd::Context,
                None,
                std::sync::Arc::new(crate::runtime::synthesis::NoopBlockSource),
            ).await.unwrap();
            let result = shell.execute_with_options(advice, kaish_kernel::ExecuteOptions::default()).await.unwrap();
            assert!(result.ok(), "name={name}, advice={advice}: {result:?}");
            let tail = d.dispatch(&[s("handoff"), s("tail"), s(name)], &caller).await;
            assert!(tail.is_ok(), "{}", tail.message());
            assert!(tail.message().contains("what you did, what is next"), "name={name}, advice={advice}, result={result:?}, tail={}", tail.message());
        }
    }

    /// `create` needs the Operator capability, as other changes to
    /// an existing context do.
    #[tokio::test]
    async fn context_create_requires_operator_with_or_without_as() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: s("coder"), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        crate::kj::test_helpers::register_rooted_context(&d, Some("assign-parent"), amy);
        // A caller context with no binding row holds no capability.
        let bare = ContextId::new();
        {
            let db = d.kernel_db().lock();
            let ws = db.get_or_create_default_workspace(amy).unwrap();
            db.insert_context_with_document(&crate::kernel_db::ContextRow {
                context_id: bare, label: Some(s("bare-caller")), system_prompt: None,
                context_state: ContextState::Live, created_at: 1, created_by: amy,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None, preset_id: None,
                concluded_at: None, last_activity_at: None, promoted_at: None, demoted_at: None, paused_at: None,
                origin_host: None, performer: None, senpai_ctx: None, persona: None, board_id: None,
            }, ws).unwrap();
        }
        let caller = caller_with_context(bare).with_actor(amy, None);
        let refused = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("assign-lane"), s("--parent"), s("assign-parent")], &caller).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("operator"), "{}", refused.message());
        assert!(d.kernel_db().lock().resolve_context("assign-lane").is_err(), "a refusal creates nothing");
        let plain = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("plain-lane"), s("--parent"), s("assign-parent")], &caller).await;
        assert!(!plain.is_ok(), "creating needs operator with no performer too (`docs/senpai-kohai.md`)");
        assert!(plain.message().contains("operator"), "{}", plain.message());
        assert!(d.kernel_db().lock().resolve_context("plain-lane").is_err());
    }

    /// Assigning a performer makes that character accountable to the caller, who
    /// directs the new context, so only a live character may assign one.
    #[tokio::test]
    async fn context_create_as_requires_a_live_character_caller() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let coder = PrincipalId::new();
        let ghost = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: s("coder"), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let parent = crate::kj::test_helpers::register_rooted_context(&d, Some("assign-parent"), amy);
        // A senpai must be held by someone; amy performs the parent.
        d.kernel_db().lock().update_performer(parent, Some(amy)).unwrap();
        let mut caller = test_caller();
        caller.context_id = Some(parent);
        let characterless = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("ghost-lane")], &caller).await;
        assert!(!characterless.is_ok(), "{}", characterless.message());
        assert!(characterless.message().contains("character sheet"), "{}", characterless.message());

        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: ghost, name: s("ghost"), created_at: 1, retired_at: Some(2), handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let retired = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("ghost-lane")], &caller.clone().with_actor(ghost, None)).await;
        assert!(!retired.is_ok() && retired.message().contains("retired"), "{}", retired.message());
        assert!(d.kernel_db().lock().resolve_context("ghost-lane").is_err(), "a refusal creates nothing");

        let assigned = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("amy-lane")], &caller.with_actor(amy, None)).await;
        assert!(assigned.is_ok(), "a live character directs what it assigns: {}", assigned.message());
    }

    #[tokio::test]
    async fn context_create_as_refuses_unknown_or_retired_without_mutation() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("as-refuses-parent"), None, principal);
        let caller = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &caller);
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: s("retired"), created_at: 1,
            retired_at: Some(2), handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let before = d.kernel_db().lock().list_documents().unwrap().len();
        for (name, expected) in [("missing", "no character named"), ("retired", "is retired")] {
            let result = d.dispatch(
                &[s("context"), s("create"), s(name), s("--name"), s("refused")], &caller,
            ).await;
            assert!(!result.is_ok());
            assert!(result.message().contains(expected), "{}", result.message());
            assert_eq!(d.kernel_db().lock().list_documents().unwrap().len(), before);
            assert!(d.kernel_db().lock().resolve_context("refused").is_err());
        }
    }

    #[tokio::test]
    async fn final_context_insert_rejects_a_performer_retired_after_validation() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let performer = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: performer,
                name: s("retired-between-checks"),
                created_at: 1,
                retired_at: Some(2),
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            context_id,
            label: Some(s("must-not-insert")),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by: amy,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None, senpai_ctx: None, persona: None, board_id: None,
        };
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, senpai: None }).unwrap_err();
        assert!(error.to_string().contains("performer must name a live character"), "{error}");
        let db = d.kernel_db().lock();
        assert!(db.get_context(context_id).unwrap().is_none());
        assert!(!db.list_documents().unwrap().iter().any(|doc| doc.document_id == context_id));
    }

    #[tokio::test]
    async fn final_context_insert_rejects_a_performer_nobody_can_review() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let performer = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: performer,
                name: s("reviewer-changed-after-validation"),
                created_at: 1,
                retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            context_id,
            label: Some(s("must-not-self-review")),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by: amy,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None, senpai_ctx: None, persona: None, board_id: None,
        };
        let top = register_context(&d, Some("held-by-performer"), None, amy);
        d.kernel_db().lock().assign_stand_in_character(top, performer).unwrap();
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, senpai: Some(top) }).unwrap_err();
        assert!(error.to_string().contains("nobody reviews") && error.to_string().contains("reviewer-changed-after-validation"), "{error}");
        let db = d.kernel_db().lock();
        assert!(db.get_context(context_id).unwrap().is_none());
        assert!(!db.list_documents().unwrap().iter().any(|doc| doc.document_id == context_id));
    }

    /// Archiving a root console would leave `root_ctx` on an archived
    /// context; rotation is the only way out of one.
    #[tokio::test]
    async fn a_root_console_is_not_archived() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let amy = d.kernel_db().lock().context_character(root).unwrap().unwrap().principal_id;
        let caller = crate::kj::KjCaller { principal_id: amy, actor_id: amy, context_id: Some(root), confirmed: true, ..test_caller() };
        let refused = d.dispatch(&[s("context"), s("archive"), root.to_hex()], &caller).await;
        assert!(!refused.is_ok(), "a root console was archived");
        assert!(refused.message().contains("root console") && refused.message().contains("kj context rotate"), "{}", refused.message());
        assert!(!d.kernel_db().lock().get_context(root).unwrap().unwrap().is_archived());
    }

    /// A context with no senpai is its character's root console, which
    /// `kj character create` makes. A kohai start with no senpai refuses, and
    /// so does clearing the senpai of a context that is not a root console.
    #[tokio::test]
    async fn only_a_root_console_has_no_senpai() {
        let d = test_dispatcher().await;
        let performer = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: performer, name: s("topless"), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let root = register_root_context(&d);
        let lane = register_context(&d, Some("topless-lane"), Some(root), test_reviewer_principal());
        d.kernel_db().lock().update_performer(lane, Some(performer)).unwrap();
        d.kernel_db().lock().set_context_senpai(lane, Some(root)).unwrap();
        let error = d.kernel_db().lock().set_context_senpai(lane, None).unwrap_err();
        assert!(error.to_string().contains("root console"), "{error}");
        assert_eq!(d.kernel_db().lock().senpai_of(lane).unwrap(), Some(root), "nothing was written");

        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            context_id, label: Some(s("topless-start")), system_prompt: None, context_state: ContextState::Live,
            created_at: 1, created_by: test_reviewer_principal(), forked_from: None,
            fork_kind: None, archived_at: None, workspace_id: None, preset_id: None, concluded_at: None,
            last_activity_at: None, promoted_at: None, demoted_at: None, paused_at: None, origin_host: None, performer: None, senpai_ctx: None, persona: None, board_id: None,
        };
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, senpai: None }).unwrap_err();
        assert!(error.to_string().contains("root console"), "{error}");
        assert!(d.kernel_db().lock().get_context(context_id).unwrap().is_none(), "nothing was inserted");
    }

    /// A person is exempt from self-review in every context they perform.
    #[tokio::test]
    async fn a_person_starts_a_kohai_under_their_console_and_rotates_it() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let amy = d.kernel_db().lock().context_character(root).unwrap().unwrap().principal_id;
        let row = |label: &str| crate::kernel_db::ContextRow {
            context_id: ContextId::new(), label: Some(label.to_string()), system_prompt: None, context_state: ContextState::Live,
            created_at: 1, created_by: amy, forked_from: None, fork_kind: None, archived_at: None,
            workspace_id: None, preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
            demoted_at: None, paused_at: None, origin_host: None, performer: None, senpai_ctx: None, persona: None, board_id: None,
        };
        let kohai = row("root-kohai");
        insert_new_context_checked(&d.kernel_db().lock(), &kohai, CharacterPlacement::Start { performer: amy, senpai: Some(root) })
            .expect("a person performs a kohai under their own console");

        let successor = row("root-successor");
        insert_new_context_checked(&d.kernel_db().lock(), &successor, CharacterPlacement::Rotate { predecessor: root })
            .expect("a person rotates their own console");
    }

    /// The default senpai, the caller's own context, follows the placing
    /// rule as `--senpai` does: a character that neither plays that context,
    /// holds its senpai, nor is its lineage root cannot start a kohai under it.
    #[tokio::test]
    async fn context_create_under_a_context_the_caller_cannot_place_under_is_refused() {
        let d = test_dispatcher().await;
        let [owner, visitor, performer] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        for (principal_id, name) in [(owner, "owner-x"), (visitor, "visitor-x"), (performer, "performer-x")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        d.kernel_db().lock().seed_test_slot_entries(performer, &[("model", "mock", "mock-model")]).unwrap();
        let root = register_root_context(&d);
        let seat = register_context(&d, Some("owner-seat"), Some(root), test_reviewer_principal());
        d.kernel_db().lock().update_performer(seat, Some(owner)).unwrap();
        d.kernel_db().lock().set_context_senpai(seat, Some(root)).unwrap();
        let visiting = crate::kj::KjCaller { principal_id: visitor, actor_id: visitor, context_id: Some(seat), privileged: true, ..test_caller() };
        let refused = d.dispatch(&[s("context"), s("create"), s("performer-x"), s("--name"), s("visited")], &visiting).await;
        assert!(!refused.is_ok(), "a visitor placed a kohai under the owner's context");
        assert!(d.kernel_db().lock().find_context_by_label("visited").unwrap().is_none(), "nothing was written");
    }

    /// A fixture for the character-positional create: a caller in a context
    /// with a character, and live characters `typed` and `untyped`, both
    /// running `coder/`.
    async fn create_fixture() -> (std::sync::Arc<crate::kj::KjDispatcher>, crate::kj::KjCaller) {
        let d = std::sync::Arc::new(test_dispatcher().await);
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        {
            let db = d.kernel_db().lock();
            for name in ["typed", "untyped"] {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: PrincipalId::new(), name: s(name), created_at: 1, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
        }
        (d, c)
    }

    fn created_label(result: &KjResult) -> String {
        assert!(result.is_ok(), "expected a created context, got: {}", result.message());
        let message = result.message();
        let start = message.find("created context '").expect("the output names the label") + "created context '".len();
        message[start..].split('\'').next().unwrap().to_string()
    }

    /// Default label comes from the character name, and the character performs
    /// the context.
    #[tokio::test]
    async fn context_create_takes_the_characters_label() {
        let (d, c) = create_fixture().await;
        let result = d.dispatch(&[s("context"), s("create"), s("typed")], &c).await;
        assert_eq!(created_label(&result), "typed");
        let row = d.kernel_db().lock().find_context_by_label("typed").unwrap().unwrap();
        let performer = d.kernel_db().lock().get_character_by_name("typed").unwrap().unwrap().principal_id;
        assert_eq!(d.kernel_db().lock().context_character(row.context_id).unwrap().unwrap().principal_id, performer);
    }

    /// Subsequent contexts for a character take the first free `<name>-N`.
    #[tokio::test]
    async fn context_create_suffixes_the_label_a_live_context_holds() {
        let (d, c) = create_fixture().await;
        let labels: Vec<String> = {
            let mut labels = Vec::new();
            for _ in 0..3 {
                labels.push(created_label(&d.dispatch(&[s("context"), s("create"), s("typed")], &c).await));
            }
            labels
        };
        assert_eq!(labels, ["typed", "typed-2", "typed-3"]);
        // A live context already holds `typed-2`'s successor name: the next free one is used.
        let held = d.dispatch(&[s("context"), s("create"), s("typed"), s("--name"), s("typed-4")], &c).await;
        assert_eq!(created_label(&held), "typed-4");
        let next = d.dispatch(&[s("context"), s("create"), s("typed")], &c).await;
        assert_eq!(created_label(&next), "typed-5");
    }

    /// Only live contexts hold labels; archiving frees the label.
    #[tokio::test]
    async fn context_create_reuses_the_name_of_an_archived_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        register_context(&d, Some("typed"), Some(parent), principal);
        let holder = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let archived = d.dispatch(&[s("context"), s("archive"), s("typed")], &holder).await;
        assert!(archived.is_ok(), "archive failed: {}", archived.message());
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: s("typed"), created_at: 1, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        crate::kj::test_helpers::give_character(&d, &holder);
        let created = d.dispatch(&[s("context"), s("create"), s("typed")], &holder).await;
        assert_eq!(created_label(&created), "typed");
    }

    /// `--name` wins over the character's name.
    #[tokio::test]
    async fn context_create_name_wins_over_the_character() {
        let (d, c) = create_fixture().await;
        let result = d.dispatch(&[s("context"), s("create"), s("typed"), s("--name"), s("other")], &c).await;
        assert_eq!(created_label(&result), "other");
        assert!(d.kernel_db().lock().find_context_by_label("typed").unwrap().is_none());
    }

    /// `--type` is rejected on `create`, `set`, and `archive --children`.
    #[tokio::test]
    async fn context_verbs_take_no_type_flag() {
        let (d, c) = create_fixture().await;
        for argv in [
            vec!["context", "create", "typed", "--name", "other", "--type", "default"],
            vec!["context", "set", ".", "--type", "default"],
            vec!["context", "archive", "--children", "--type", "default"],
        ] {
            let result = d.dispatch(&argv.iter().map(|a| s(a)).collect::<Vec<_>>(), &c).await;
            let KjResult::Err(message) = result else { panic!("{argv:?}: expected a refusal, got {result:?}") };
            assert!(message.contains("--type"), "{argv:?}: {message}");
        }
        assert!(d.kernel_db().lock().find_context_by_label("other").unwrap().is_none(), "nothing was created");
    }

    /// A `--name` a live context holds refuses; it does not suffix.
    #[tokio::test]
    async fn context_create_refuses_a_taken_name() {
        let (d, c) = create_fixture().await;
        let first = d.dispatch(&[s("context"), s("create"), s("typed"), s("--name"), s("lane")], &c).await;
        assert!(first.is_ok(), "{}", first.message());
        let again = d.dispatch(&[s("context"), s("create"), s("typed"), s("--name"), s("lane")], &c).await;
        assert!(!again.is_ok(), "expected a refusal, got: {}", again.message());
        assert!(d.kernel_db().lock().find_context_by_label("lane-2").unwrap().is_none(), "--name never suffixes");
    }

    /// A person can perform a created context using their rc directory.
    #[tokio::test]
    async fn context_create_needs_no_type_for_a_character_or_a_person() {
        let (d, c) = create_fixture().await;
        let untyped = d.dispatch(&[s("context"), s("create"), s("untyped")], &c).await;
        assert_eq!(created_label(&untyped), "untyped");
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: s("boss"), created_at: 1, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
        let person = d.dispatch(&[s("context"), s("create"), s("boss")], &c).await;
        assert_eq!(created_label(&person), "boss");
    }

    /// `--as` is gone; the character is the positional.
    #[tokio::test]
    async fn context_create_has_no_as_flag() {
        let (d, c) = create_fixture().await;
        let result = d.dispatch(&[s("context"), s("create"), s("--as"), s("typed"), s("lane")], &c).await;
        let KjResult::Err(message) = result else { panic!("expected a refusal, got {result:?}") };
        assert!(message.contains("--as"), "{message}");
        assert!(d.kernel_db().lock().find_context_by_label("lane").unwrap().is_none(), "nothing was created");
    }

    /// The character is required.
    #[tokio::test]
    async fn context_create_requires_a_character() {
        let (d, c) = create_fixture().await;
        let result = d.dispatch(&[s("context"), s("create"), s("--name"), s("lane")], &c).await;
        let KjResult::Err(message) = result else { panic!("expected a refusal, got {result:?}") };
        assert!(message.to_uppercase().contains("CHARACTER") && message.contains("required"), "{message}");
    }

    /// A performer with no rc directory refuses create before inserting any row.
    #[tokio::test]
    async fn context_create_refuses_a_performer_with_no_rc_dir() {
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: "dirless".into(), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();

        let result = d.dispatch(&[s("context"), s("create"), s("dirless"), s("--name"), s("x")], &c).await;
        assert!(!result.is_ok(), "expected error, got: {}", result.message());
        assert!(result.message().contains("kj character set dirless --rc <dir>"), "{}", result.message());
        assert!(
            !d.kernel_db().lock().list_active_contexts().unwrap().iter().any(|r| r.label.as_deref() == Some("x")),
            "a refused create must not leave a row"
        );
    }

    /// Pre-commit create-bucket check requires a create script in the
    /// performer's rc directory.
    #[tokio::test]
    async fn context_create_checks_the_performers_create_bucket() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        install_rc_script_file(&d, "/config/rc/hollow/fork/S00-only-fork.kai", "echo fork").await;
        install_rc_script_file(&d, "/config/rc/filled/create/S00-mark.kai", "echo filled-ran").await;
        let hollow = crate::kj::test_helpers::rc_dir_performer(&d.kernel_db().lock(), "hollow");
        let filled = crate::kj::test_helpers::rc_dir_performer(&d.kernel_db().lock(), "filled");

        let refused = d.dispatch(&[s("context"), s("create"), s(&hollow), s("--name"), s("h")], &c).await;
        assert!(!refused.is_ok(), "expected error, got: {}", refused.message());
        assert!(refused.message().contains("/config/rc/hollow/create"), "{}", refused.message());
        assert!(
            !d.kernel_db().lock().list_active_contexts().unwrap().iter().any(|r| r.label.as_deref() == Some("h")),
            "a refused create must not leave a row"
        );

        let made = d.dispatch(&[s("context"), s("create"), s(&filled), s("--name"), s("f")], &c).await;
        assert!(made.is_ok(), "{}", made.message());
        let ctx = d.kernel_db().lock().find_context_by_label("f").unwrap().unwrap();
        let ran = d.block_store().block_snapshots(ctx.context_id).unwrap().iter().any(|b| b.content.contains("filled-ran"));
        assert!(ran, "the performer's create lifecycle ran");
    }

    #[tokio::test]
    async fn context_create_duplicate_label() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);
        // First create succeeds
        let r1 = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("dup")], &c).await;
        assert!(r1.is_ok());

        // Second create with same label should fail
        let r2 = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("dup")], &c).await;
        assert!(!r2.is_ok(), "expected error, got: {}", r2.message());
    }

    #[tokio::test]
    async fn context_help() {
        let d = test_dispatcher().await;
        let c = test_caller();
        // `--help` routes through clap's DisplayHelp (the bare `help` word is no
        // longer special). Assert on the clap-rendered usage + a known verb.
        let result = d.dispatch(&[s("context"), s("--help")], &c).await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("Usage")
                && result.message().contains("switch")
                && result.message().contains("promote")
                && result.message().contains("demote")
                && result.message().contains("pause")
                && result.message().contains("resume"),
            "clap help should list usage + verbs (incl. the ring-placement ones): {}",
            result.message()
        );
    }

    /// `--system-prompt` and invalid `--env` commit atomically (failure rolls
    /// back the entire transaction).
    #[tokio::test]
    async fn context_set_partial_failure_commits_nothing() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("atomic"), None, principal);
        let before = d.kernel_db().lock().get_context(ctx).unwrap().unwrap();
        assert!(before.system_prompt.is_none(), "fixture starts without a system prompt");

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[
                    s("context"),
                    s("set"),
                    s("."),
                    s("--system-prompt"),
                    s("changed"),
                    s("--env"),
                    s("1BAD=y"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "an invalid env key must fail the whole set");

        let after = d.kernel_db().lock().get_context(ctx).unwrap().unwrap();
        assert_eq!(
            after.system_prompt, before.system_prompt,
            "the system prompt must not be committed when a later field fails"
        );
        assert!(
            d.kernel_db().lock().get_context_env(ctx).unwrap().is_empty(),
            "no env row either"
        );
    }
    #[tokio::test]
    async fn context_hydrate_sets_marks_tail_and_clears() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("hydra"), None, principal);
        // Seed a block so the default prefix marker (current tail) resolves.
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        let tail = d
            .block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap();
        let c = caller_with_context(ctx);

        let r = d
            .dispatch(&[s("context"), s("hydrate"), s("--window"), s("5")], &c)
            .await;
        assert!(r.is_ok(), "hydrate failed: {}", r.message());
        assert_eq!(
            d.kernel_db().lock().get_hydration_policy(ctx).unwrap(),
            Some((tail, 5)),
            "marker defaults to the current tail, window 5"
        );

        let r2 = d.dispatch(&[s("context"), s("hydrate"), s("--clear")], &c).await;
        assert!(r2.is_ok(), "clear failed: {}", r2.message());
        assert!(
            d.kernel_db().lock().get_hydration_policy(ctx).unwrap().is_none(),
            "clear reverts to hydrate-everything"
        );
    }

    #[tokio::test]
    async fn context_hydrate_requires_window_or_clear() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("hydra2"), None, principal);
        let c = caller_with_context(ctx);
        let r = d.dispatch(&[s("context"), s("hydrate")], &c).await;
        assert!(!r.is_ok(), "bare hydrate must error (no --window, no --clear)");
        assert!(r.message().contains("--window"), "got: {}", r.message());
    }

    #[tokio::test]
    async fn context_hydrate_rejects_window_zero() {
        // window 0 → prefix-only → the just-inserted user prompt (in the tail)
        // never reaches the wire; the turn answers a prompt the model can't see
        // (or 400s on an assistant-final / empty messages). Reject at the verb.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("hydra-w0"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap();
        let c = caller_with_context(ctx);

        let r = d
            .dispatch(&[s("context"), s("hydrate"), s("--window"), s("0")], &c)
            .await;
        assert!(!r.is_ok(), "--window 0 must error");
        assert!(r.message().contains("window"), "got: {}", r.message());
        assert!(
            d.kernel_db().lock().get_hydration_policy(ctx).unwrap().is_none(),
            "a rejected --window 0 must not persist a policy"
        );
    }

    #[tokio::test]
    async fn context_hydrate_rejects_mark_not_in_context() {
        // A parseable but non-existent --mark would persist durably, then
        // fail-safe to the whole log every turn — the cost guard silently OFF
        // forever. Validate the block exists in the target context.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("hydra-mark"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap();
        let c = caller_with_context(ctx);

        // Parseable BlockId, but never inserted into this context.
        let phantom = kaijutsu_types::BlockId::new(ctx, PrincipalId::new(), 9999).to_key();
        let r = d
            .dispatch(
                &[s("context"), s("hydrate"), s("--window"), s("4"), s("--mark"), s(&phantom)],
                &c,
            )
            .await;
        assert!(!r.is_ok(), "a --mark not in the context must error");
        assert!(
            r.message().contains("not in") || r.message().contains("not found"),
            "got: {}",
            r.message()
        );
        assert!(
            d.kernel_db().lock().get_hydration_policy(ctx).unwrap().is_none(),
            "a rejected --mark must not persist a policy"
        );
    }

    #[tokio::test]
    async fn context_log_shows_lineage() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let root = register_context(&d, Some("root"), None, principal);
        let child = register_context(&d, Some("child"), Some(root), principal);

        let c = caller_with_context(child);
        let result = d.dispatch(&[s("context"), s("log")], &c).await;
        assert!(result.is_ok(), "log failed: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("child"), "output: {msg}");
        assert!(msg.contains("root"), "output: {msg}");
    }

    #[tokio::test]
    async fn context_archive_requires_latch() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("doomed"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("doomed")], &c)
            .await;
        assert!(result.is_latch(), "expected latch, got: {:?}", result);
    }

    #[tokio::test]
    async fn context_archive_confirmed() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("target"), Some(parent), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("target")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());
        assert!(
            result.message().contains("archived"),
            "msg: {}",
            result.message()
        );

        // Verify archived
        let db = d.kernel_db().lock();
        let row = db.get_context(target).unwrap().unwrap();
        assert!(row.archived_at.is_some());
    }

    #[tokio::test]
    async fn context_rename_current_updates_db_and_drift_index() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("oldname"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(&[s("context"), s("rename"), s("newname")], &c)
            .await;
        assert!(result.is_ok(), "rename failed: {}", result.message());
        assert!(result.message().contains("oldname"), "{}", result.message());
        assert!(result.message().contains("newname"), "{}", result.message());

        // DB is the authority.
        {
            let db = d.kernel_db().lock();
            let row = db.get_context(ctx).unwrap().unwrap();
            assert_eq!(row.label.as_deref(), Some("newname"));
        }
        // The live label index followed (the mirror the verb must not skip).
        {
            let router = d.drift_router().read();
            let h = router.get(ctx).expect("still registered");
            assert_eq!(h.label.as_deref(), Some("newname"));
        }
    }

    #[tokio::test]
    async fn context_rename_by_ref_and_resolves_after() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let home = register_context(&d, Some("home"), None, principal);
        let _other = register_context(&d, Some("scratchpad"), None, principal);

        let c = caller_with_context(home);
        let result = d
            .dispatch(
                &[s("context"), s("rename"), s("workbench"), s("--context"), s("scratchpad")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "rename failed: {}", result.message());

        // The new label resolves as a context ref end-to-end.
        let info = d
            .dispatch(&[s("context"), s("info"), s("workbench")], &c)
            .await;
        assert!(info.is_ok(), "info by new label failed: {}", info.message());
    }

    #[tokio::test]
    async fn context_rename_refuses_taken_label() {
        // Label-stealing is `retag`'s (latched) job — rename must refuse.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let a = register_context(&d, Some("alpha"), None, principal);
        let _b = register_context(&d, Some("beta"), None, principal);

        let c = caller_with_context(a);
        let result = d
            .dispatch(&[s("context"), s("rename"), s("beta")], &c)
            .await;
        assert!(!result.is_ok(), "rename onto a taken label must fail");
        assert!(
            result.message().contains("already in use"),
            "msg: {}",
            result.message()
        );

        // The original label survives the refused rename.
        let db = d.kernel_db().lock();
        let row = db.get_context(a).unwrap().unwrap();
        assert_eq!(row.label.as_deref(), Some("alpha"));
    }

    /// Archive is one row, never a subtree: a child keeps its state and its
    /// parent edge, so the lineage above it stays in the graph.
    #[tokio::test]
    async fn context_archive_leaves_children_live_with_their_parent_edge() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let root = register_context(&d, Some("root"), None, principal);
        let old = register_context(&d, Some("old-root"), Some(root), principal);
        let child = register_context(&d, Some("child"), Some(old), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, root);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("old-root")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());
        assert_eq!(result.message(), "archived old-root");

        let db = d.kernel_db().lock();
        assert!(db.get_context(old).unwrap().unwrap().archived_at.is_some());
        let child_row = db.get_context(child).unwrap().unwrap();
        assert!(child_row.archived_at.is_none(), "the child was archived with its parent");
        assert_eq!(child_row.context_state, kaijutsu_types::ContextState::Live);
        assert_eq!(child_row.forked_from, Some(old), "the child lost its parent");
        let router = d.drift_router().read();
        assert_eq!(router.get(child).unwrap().state, kaijutsu_types::ContextState::Live);
    }

    /// The name of an archived context can be given again — the daily root
    /// rotation depends on it — and the archived row keeps its own copy.
    #[tokio::test]
    async fn context_create_may_reuse_an_archived_label() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let old = register_context(&d, Some("console-old"), Some(parent), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("console-old")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        crate::kj::test_helpers::give_character(&d, &c);
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("console-old")], &c)
            .await;
        assert!(result.is_ok(), "create over an archived label failed: {}", result.message());

        let db = d.kernel_db().lock();
        let holder = db.find_context_by_label("console-old").unwrap().expect("a live holder");
        assert_ne!(holder.context_id, old);
        assert_eq!(db.get_context(old).unwrap().unwrap().label.as_deref(), Some("console-old"));
        let router = d.drift_router().read();
        assert_eq!(router.resolve_context("console-old").unwrap(), holder.context_id);
    }

    #[tokio::test]
    async fn context_archive_flips_drift_router_state() {
        // M2-B3: archive must mark the in-memory drift router state as
        // Archived so an active session can't resurrect the context with
        // the next op (the constellation archive-while-joined bug).
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("target"), Some(parent), principal);

        // Sanity: target is Live in drift router pre-archive.
        {
            let router = d.drift_router().read();
            let h = router.get(target).expect("target registered");
            assert_eq!(h.state, kaijutsu_types::ContextState::Live);
        }

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("target")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        // Drift router state must reflect archive.
        let router = d.drift_router().read();
        let h = router.get(target).expect("still registered");
        assert_eq!(
            h.state,
            kaijutsu_types::ContextState::Archived,
            "drift router state should be Archived post-archive"
        );
    }

    #[tokio::test]
    async fn context_archive_drops_the_contexts_live_hud_entry() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("target"), Some(parent), principal);
        d.kernel().hud().record_vibe(target, Some("🌊"));
        d.kernel().hud().record_vibe(parent, Some("🌊"));
        assert_eq!(d.kernel().hud().snapshot(target).vibe.as_deref(), Some("🌊"));

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d.dispatch(&[s("context"), s("archive"), s("target")], &c).await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        assert_eq!(d.kernel().hud().snapshot(target).vibe, None, "the archived context's entry is gone");
        assert_eq!(d.kernel().hud().snapshot(parent).vibe.as_deref(), Some("🌊"), "others are untouched");
    }

    #[tokio::test]
    async fn context_promote_then_reprompt_is_no_op() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("risingstar"), None, principal);
        let steward = register_context(&d, Some("steward"), None, principal);

        let c = caller_with_context(steward);
        let result = d
            .dispatch(&[s("context"), s("promote"), s("risingstar")], &c)
            .await;
        assert!(result.is_ok(), "promote failed: {}", result.message());
        assert!(result.message().contains("promoted"), "msg: {}", result.message());

        let stamp = {
            let db = d.kernel_db().lock();
            db.get_context(ctx).unwrap().unwrap().promoted_at.unwrap()
        };

        // Re-promote is an honest no-op, not a restamp.
        let result = d
            .dispatch(&[s("context"), s("promote"), s("risingstar")], &c)
            .await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("already promoted"),
            "msg: {}",
            result.message()
        );
        let db = d.kernel_db().lock();
        assert_eq!(db.get_context(ctx).unwrap().unwrap().promoted_at, Some(stamp));
    }

    #[tokio::test]
    async fn context_demote_ladder_via_dispatch() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("falling"), None, principal);
        let steward = register_context(&d, Some("steward"), None, principal);
        let mut c = caller_with_context(steward);

        d.dispatch(&[s("context"), s("promote"), s("falling")], &c)
            .await;

        // promoted → unpromoted
        let result = d
            .dispatch(&[s("context"), s("demote"), s("falling")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("unpromoted"), "msg: {}", result.message());

        // neither → demoted
        let result = d
            .dispatch(&[s("context"), s("demote"), s("falling")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("demoted"), "msg: {}", result.message());

        // already demoted → archived once confirmed, and the drift router
        // reflects it
        c.confirmed = true;
        let result = d
            .dispatch(&[s("context"), s("demote"), s("falling")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("archived"), "msg: {}", result.message());

        let router = d.drift_router().read();
        let h = router.get(ctx).expect("still registered");
        assert_eq!(h.state, kaijutsu_types::ContextState::Archived);
    }

    #[tokio::test]
    async fn context_pause_and_resume_round_trip() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("napping"), None, principal);
        let c = caller_with_context(ctx);

        let result = d
            .dispatch(&[s("context"), s("pause"), s("napping")], &c)
            .await;
        assert!(result.is_ok(), "pause failed: {}", result.message());
        assert!(result.message().contains("paused"));
        {
            let db = d.kernel_db().lock();
            assert!(db.get_context(ctx).unwrap().unwrap().paused_at.is_some());
        }

        let result = d
            .dispatch(&[s("context"), s("resume"), s("napping")], &c)
            .await;
        assert!(result.is_ok(), "resume failed: {}", result.message());
        assert!(result.message().contains("resumed"));
        let db = d.kernel_db().lock();
        assert_eq!(db.get_context(ctx).unwrap().unwrap().paused_at, None);
    }

    /// The house as `kaijutsu-server bootstrap` builds it. amy (a root)
    /// plays her root console `amy` (her sheet's `root_ctx`); the console
    /// (her sheet's `console_ctx`) sits under it, played by the model
    /// character `rootbot`; banto plays the director seat `banto` under
    /// `amy`, and coder plays `lane` under banto's seat. bob (another root)
    /// plays his root console `bob`, and `elsewhere` is a worker in bob's
    /// lineage, played by `other`. The rules read the pointers and the
    /// performers. The root, console, and director
    /// seats hold Operator, as their rc grants it; the workers do not.
    struct PlacementFixture {
        d: std::sync::Arc<crate::kj::KjDispatcher>,
        amy: PrincipalId,
        rootbot: PrincipalId,
        banto: PrincipalId,
        coder: PrincipalId,
        bob: PrincipalId,
        root: ContextId,
        console: ContextId,
        seat: ContextId,
        lane: ContextId,
        bob_root: ContextId,
        elsewhere: ContextId,
    }

    async fn placement_fixture() -> PlacementFixture {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let [amy, rootbot, banto, coder, bob, other] = std::array::from_fn(|_| PrincipalId::new());
        let root = register_context(&d, Some("amy"), None, amy);
        let console = register_context(&d, Some("console"), Some(root), amy);
        let seat = register_context(&d, Some("banto"), Some(root), amy);
        let lane = register_context(&d, Some("lane"), Some(seat), banto);
        let bob_root = register_context(&d, Some("bob"), None, bob);
        let elsewhere = register_context(&d, Some("elsewhere"), Some(bob_root), bob);
        let mut db = d.kernel_db().lock();
        for (principal_id, name, root) in [
            (amy, "placement-amy", true), (rootbot, "placement-rootbot", false), (banto, "placement-banto", false),
            (coder, "placement-coder", false), (bob, "placement-bob", true), (other, "placement-other", false),
        ] {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(if root { "person" } else { "kohai" }.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: s(name), created_at: 1, retired_at: None, handoff_ctx: None, root_ctx: None, root,
            }).unwrap();
        }
        for (context, performer) in [
            (root, amy), (console, rootbot), (seat, banto), (lane, coder), (bob_root, bob), (elsewhere, other),
        ] {
            db.update_performer(context, Some(performer)).unwrap();
        }
        db.set_character_root_ctx(amy, Some(root)).unwrap();
        db.set_character_root_ctx(bob, Some(bob_root)).unwrap();
        db.set_character_console_ctx(amy, Some(console)).unwrap();
        let mut operator = crate::mcp::ContextToolBinding::new();
        operator.grant(crate::mcp::Capability::Operator);
        let mut worker = crate::mcp::ContextToolBinding::new();
        worker.grant(crate::mcp::Capability::Fork);
        for (context, binding) in [
            (root, &operator), (console, &operator), (seat, &operator), (bob_root, &operator),
            (lane, &worker), (elsewhere, &worker),
        ] {
            db.upsert_context_binding(context, binding).unwrap();
        }
        drop(db);
        PlacementFixture { d, amy, rootbot, banto, coder, bob, root, console, seat, lane, bob_root, elsewhere }
    }

    fn placement_caller(context: ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
        crate::kj::KjCaller {
            principal_id: PrincipalId::new(), actor_id: actor, reviewer_id: None, context_id: Some(context),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: false,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    fn placement_row(f: &PlacementFixture, context: ContextId) -> crate::kernel_db::ContextRow {
        f.d.kernel_db().lock().get_context(context).unwrap().unwrap()
    }

    fn placement_unchanged(row: &crate::kernel_db::ContextRow) -> bool {
        row.promoted_at.is_none() && row.demoted_at.is_none() && row.concluded_at.is_none() && !row.is_archived()
    }

    /// The console moves a director's seat, and itself.
    #[tokio::test]
    async fn the_root_console_places_a_directors_seat_and_itself() {
        let f = placement_fixture().await;
        let console = placement_caller(f.console, f.rootbot);
        for verb in ["promote", "demote", "demote", "conclude"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("banto")], &console).await;
            assert!(result.is_ok(), "the console may {verb} the director's seat: {}", result.message());
        }
        let row = placement_row(&f, f.seat);
        assert!(row.demoted_at.is_some() && row.concluded_at.is_some(), "{row:?}");

        let result = f.d.dispatch(&[s("context"), s("promote"), s("console")], &console).await;
        assert!(result.is_ok(), "the console may promote itself: {}", result.message());
        assert!(placement_row(&f, f.console).promoted_at.is_some());
    }

    /// A human root moves any context: a worker, a director's seat, the
    /// console, another human root, and its own root.
    #[tokio::test]
    async fn a_human_root_places_any_context() {
        let f = placement_fixture().await;
        let amy = placement_caller(f.root, f.amy);
        for target in ["lane", "elsewhere", "banto", "console", "bob", "amy"] {
            for verb in ["promote", "demote", "demote"] {
                let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &amy).await;
                assert!(result.is_ok(), "a human root may {verb} {target}: {}", result.message());
            }
        }
        for target in ["lane", "banto", "console"] {
            let result = f.d.dispatch(&[s("context"), s("conclude"), s(target)], &amy).await;
            assert!(result.is_ok(), "a human root may conclude {target}: {}", result.message());
        }
        assert!(placement_row(&f, f.root).demoted_at.is_some());
        assert!(placement_row(&f, f.console).concluded_at.is_some());
    }

    /// Conclusion has no undo, and a concluded context refuses drifts, so
    /// nobody concludes a human root, not even the human root itself.
    #[tokio::test]
    async fn nobody_concludes_a_human_root() {
        let f = placement_fixture().await;
        for (caller, who) in [(placement_caller(f.root, f.amy), "amy"), (placement_caller(f.console, f.rootbot), "console")] {
            let result = f.d.dispatch(&[s("context"), s("conclude"), s("amy")], &caller).await;
            assert!(!result.is_ok(), "{who} may not conclude a human root: {}", result.message());
            assert!(result.message().contains("rotate"), "the refusal names the alternative: {}", result.message());
        }
        assert!(placement_row(&f, f.root).concluded_at.is_none());
    }

    /// A director moves any context in the house that is not a root, the
    /// console, or its own: here a worker in another root's lineage.
    #[tokio::test]
    async fn a_director_places_a_worker_outside_its_lineage() {
        let f = placement_fixture().await;
        let banto = placement_caller(f.seat, f.banto);
        for verb in ["promote", "demote", "demote", "conclude"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("elsewhere")], &banto).await;
            assert!(result.is_ok(), "the director may {verb} elsewhere: {}", result.message());
        }
        let row = placement_row(&f, f.elsewhere);
        assert!(row.demoted_at.is_some() && row.concluded_at.is_some(), "{row:?}");
    }

    /// A director does not move its own seat, whether it names the context
    /// it runs in or another context its character plays. The refusal
    /// says to ask the console.
    #[tokio::test]
    async fn a_director_is_refused_on_its_own_seat() {
        let f = placement_fixture().await;
        let second = register_context(&f.d, Some("banto-2"), Some(f.root), f.amy);
        f.d.kernel_db().lock().update_performer(second, Some(f.banto)).unwrap();
        let banto = placement_caller(f.seat, f.banto);
        for (target, id) in [("banto", f.seat), ("banto-2", second)] {
            for verb in ["promote", "demote", "conclude"] {
                let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &banto).await;
                assert!(!result.is_ok(), "the director may not {verb} its own {target}: {}", result.message());
                assert!(result.message().contains("ask the console"), "the refusal says who to ask: {}", result.message());
                assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
            }
        }
    }

    /// A worker without Operator moves nothing. Another context's refusal
    /// names the capability and the characters that answer for the worker's
    /// context, its senpai's performer and its lineage root, or the console;
    /// its own context's refusal says to ask the console.
    #[tokio::test]
    async fn a_worker_without_operator_places_nothing() {
        let f = placement_fixture().await;
        let coder = placement_caller(f.lane, f.coder);
        for verb in ["promote", "demote", "conclude"] {
            let other = f.d.dispatch(&[s("context"), s(verb), s("elsewhere")], &coder).await;
            assert!(!other.is_ok(), "coder may not {verb} elsewhere: {}", other.message());
            assert!(other.message().contains("'operator'"), "the refusal names the capability: {}", other.message());
            assert!(other.message().contains("placement-banto, who performs this context's senpai, or placement-amy, this context's lineage root, \
                or the console"), "the refusal names who answers for the lane: {}", other.message());
            assert!(!other.message().contains("director"), "{}", other.message());

            let own = f.d.dispatch(&[s("context"), s(verb), s("lane")], &coder).await;
            assert!(!own.is_ok(), "coder may not {verb} its own lane: {}", own.message());
            assert!(own.message().contains("ask the console"), "{}", own.message());
        }
        assert!(placement_unchanged(&placement_row(&f, f.elsewhere)));
        assert!(placement_unchanged(&placement_row(&f, f.lane)));
    }

    /// Only the console or a person moves a root console or the console. A
    /// director with Operator is refused on both. The console itself may not
    /// demote or conclude a root console, or demote itself: only a person
    /// does, and for the console only the person whose console it is.
    #[tokio::test]
    async fn only_root_places_a_root_or_the_console() {
        let f = placement_fixture().await;
        let banto = placement_caller(f.seat, f.banto);
        for (target, id) in [("amy", f.root), ("console", f.console), ("bob", f.bob_root)] {
            for verb in ["promote", "demote", "conclude"] {
                let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &banto).await;
                assert!(!result.is_ok(), "the director may not {verb} {target}: {}", result.message());
                assert!(result.message().contains("console"), "{}", result.message());
            }
            assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
        }

        let console = placement_caller(f.console, f.rootbot);
        for (verb, target) in [("demote", "amy"), ("demote", "bob")] {
            let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &console).await;
            assert!(!result.is_ok(), "the console may not {verb} {target}: {}", result.message());
            assert!(result.message().contains("only a person"), "{}", result.message());
        }
        let result = f.d.dispatch(&[s("context"), s("demote"), s("console")], &console).await;
        assert!(!result.is_ok(), "the console may not demote itself: {}", result.message());
        assert!(result.message().contains("amy's console") && result.message().contains("only placement-amy"), "{}", result.message());
        for id in [f.root, f.bob_root, f.console] {
            assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
        }
    }

    /// root privilege follows the human: a live root character acting from
    /// inside a worker that lacks Operator demotes and archives that worker,
    /// as a client's key on the worker's card does. The worker's model seat
    /// in the same context is refused both.
    #[tokio::test]
    async fn a_root_character_places_and_archives_from_inside_a_lane() {
        let f = placement_fixture().await;
        let coder = placement_caller(f.lane, f.coder);
        let demote = f.d.dispatch(&[s("context"), s("demote"), s("lane")], &coder).await;
        assert!(!demote.is_ok(), "the lane's model seat may not demote it: {}", demote.message());
        let mut coder_confirmed = coder.clone();
        coder_confirmed.confirmed = true;
        let archive = f.d.dispatch(&[s("context"), s("archive"), s("lane")], &coder_confirmed).await;
        assert!(!archive.is_ok(), "the lane's model seat may not archive it: {}", archive.message());
        assert!(archive.message().contains("'operator'"), "{}", archive.message());
        assert!(placement_unchanged(&placement_row(&f, f.lane)));

        let mut amy = placement_caller(f.lane, f.amy);
        for verb in ["promote", "demote", "demote"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("lane")], &amy).await;
            assert!(result.is_ok(), "amy may {verb} the lane from inside it: {}", result.message());
        }
        for (verb, target) in [("demote", "console"), ("conclude", "console"), ("demote", "banto")] {
            let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &amy).await;
            assert!(result.is_ok(), "amy may {verb} {target} from the lane: {}", result.message());
        }
        let conclude = f.d.dispatch(&[s("context"), s("conclude"), s("amy")], &amy).await;
        assert!(!conclude.is_ok(), "nobody concludes a human root: {}", conclude.message());

        let latched = f.d.dispatch(&[s("context"), s("archive"), s("lane")], &amy).await;
        assert!(latched.is_latch(), "archive still needs --confirm: {latched:?}");
        amy.confirmed = true;
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("lane")], &amy).await;
        assert!(archived.is_ok(), "amy may archive the lane from inside it: {}", archived.message());
        assert!(placement_row(&f, f.lane).is_archived());
    }

    /// The narrow exception follows the live senpai seat, not fork provenance
    /// or the actor alone. It does not grant authority over judge shadows.
    #[tokio::test]
    async fn a_senpai_without_operator_archives_only_its_direct_kohai() {
        let f = placement_fixture().await;
        let shadow = register_context(&f.d, Some("judge-lane"), Some(f.seat), f.banto);
        let fork = register_context(&f.d, Some("provenance-only"), Some(f.seat), f.banto);
        {
            let mut db = f.d.kernel_db().lock();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Fork);
            db.upsert_context_binding(f.seat, &binding).unwrap();
            db.update_performer(shadow, Some(f.coder)).unwrap();
            db.mark_judge_shadow(shadow).unwrap();
            db.set_context_senpai(fork, Some(f.root)).unwrap();
        }
        let mut senpai = placement_caller(f.seat, f.banto);
        let archive = |target: &str| vec![s("context"), s("archive"), s(target)];
        let result = f.d.dispatch(&archive("lane"), &senpai).await;
        assert!(result.is_latch(), "archive still needs confirmation: {result:?}");
        senpai.confirmed = true;
        for (target, id, caller) in [
            ("judge-lane", shadow, senpai.clone()),
            ("provenance-only", fork, senpai.clone()),
            ("lane", f.lane, crate::kj::KjCaller { actor_id: f.coder, ..senpai.clone() }),
            ("lane", f.lane, crate::kj::KjCaller { context_id: Some(f.elsewhere), ..senpai.clone() }),
        ] {
            let refused = f.d.dispatch(&archive(target), &caller).await;
            assert!(!refused.is_ok() && refused.message().contains("'operator'"), "{target}: {refused:?}");
            assert!(!placement_row(&f, id).is_archived());
        }
        let archived = f.d.dispatch(&archive("lane"), &senpai).await;
        assert!(archived.is_ok(), "{}", archived.message());
        assert!(placement_row(&f, f.lane).is_archived());
    }

    /// A senpai without `operator` creates the characters it supervises (its
    /// kohai), not a banto: the create rc of a banto binds `operator`.
    #[tokio::test]
    async fn a_senpai_without_operator_creates_only_kohai() {
        let f = placement_fixture().await;
        {
            let mut db = f.d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: s("a-banto"), created_at: 1, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Senpai);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let senpai = placement_caller(f.lane, f.coder);
        let refused = f.d.dispatch(&[s("context"), s("create"), s("a-banto"), s("--name"), s("boss")], &senpai).await;
        assert!(!refused.is_ok(), "a senpai must not create a banto: {refused:?}");
        assert!(refused.message().contains("kohai"), "{}", refused.message());
        assert!(f.d.kernel_db().lock().find_context_by_label("boss").unwrap().is_none());

        let made = f.d.dispatch(&[s("context"), s("create"), s("placement-coder"), s("--name"), s("lane2")], &senpai).await;
        assert!(made.is_ok(), "a senpai creates a kohai: {}", made.message());
    }

    /// The rule yields the create path's own errors first: an unknown
    /// character and a character with no rc directory are not "not kohai".
    #[tokio::test]
    async fn a_senpai_create_keeps_the_actionable_errors() {
        let f = placement_fixture().await;
        {
            let mut db = f.d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: s("no-rc"), created_at: 1, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Senpai);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let senpai = placement_caller(f.lane, f.coder);
        let missing = f.d.dispatch(&[s("context"), s("create"), s("ghost")], &senpai).await;
        assert!(missing.message().contains("no character named"), "{}", missing.message());
        let no_rc = f.d.dispatch(&[s("context"), s("create"), s("no-rc")], &senpai).await;
        assert!(no_rc.message().contains("no rc directory"), "{}", no_rc.message());
    }

    /// A live root character acting from a senpai seat keeps full create reach.
    #[tokio::test]
    async fn a_live_root_from_a_senpai_seat_creates_any_character() {
        let f = placement_fixture().await;
        {
            let mut db = f.d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: s("a-banto"), created_at: 1, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Senpai);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let amy = placement_caller(f.lane, f.amy);
        let result = f.d.dispatch(&[s("context"), s("create"), s("a-banto"), s("--name"), s("boss")], &amy).await;
        assert!(!result.message().contains("only kohai"), "{}", result.message());
    }

    /// root privilege follows the human for rotate as for archive: a live
    /// root character rotates a worker that lacks Operator, as `Ctrl+A r`
    /// does on a coder seat. The worker's model seat is refused.
    #[test]
    fn a_root_character_rotates_from_inside_a_lane() {
        crate::on_rc_thread(a_root_character_rotates_from_inside_a_lane_body);
    }

    async fn a_root_character_rotates_from_inside_a_lane_body() {
        let f = placement_fixture().await;
        let coder = placement_caller(f.lane, f.coder);
        let refused = f.d.dispatch(&[s("context"), s("rotate"), s("lane")], &coder).await;
        assert!(!refused.is_ok(), "the lane's model seat may not rotate it: {}", refused.message());
        assert!(refused.message().contains("'operator'"), "{}", refused.message());

        let amy = placement_caller(f.lane, f.amy);
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("lane")], &amy).await;
        assert!(
            !rotated.message().contains("'operator'"),
            "a live root character needs no capability to rotate: {}",
            rotated.message()
        );
    }

    /// A retired root character is no longer anyone's hands: it gets no
    /// root privilege from a context that lacks Operator.
    #[tokio::test]
    async fn a_retired_root_character_has_no_root_privilege() {
        let f = placement_fixture().await;
        f.d.kernel_db().lock().retire_character(f.amy, 2).unwrap();
        let amy = placement_caller(f.lane, f.amy);
        let result = f.d.dispatch(&[s("context"), s("demote"), s("elsewhere")], &amy).await;
        assert!(!result.is_ok(), "a retired root has no privilege: {}", result.message());
        assert!(placement_unchanged(&placement_row(&f, f.elsewhere)));
    }

    /// A model seat acting from inside a root console has no person authority.
    #[tokio::test]
    async fn a_root_console_grants_a_model_seat_nothing() {
        let f = placement_fixture().await;
        let banto = placement_caller(f.root, f.banto);
        for (verb, target) in [("demote", "console"), ("conclude", "console"), ("demote", "bob")] {
            let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &banto).await;
            assert!(!result.is_ok(), "banto may not {verb} {target} from amy's root console: {}", result.message());
        }
        for id in [f.console, f.bob_root] {
            assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
        }
    }

    /// Console authority comes from the sheet pointer, not the `console-2` label.
    #[tokio::test]
    async fn a_console_labeled_context_no_sheet_names_is_not_the_console() {
        let f = placement_fixture().await;
        let other = register_context(&f.d, Some("console-2"), Some(f.root), f.amy);
        {
            let db = f.d.kernel_db().lock();
            db.update_performer(other, Some(f.rootbot)).unwrap();
        }
        let impostor = placement_caller(other, f.rootbot);
        let result = f.d.dispatch(&[s("context"), s("promote"), s("amy")], &impostor).await;
        assert!(!result.is_ok(), "a console-labeled context no sheet names is not the console: {}", result.message());
        assert!(result.message().contains("root console"), "the refusal names the pointer: {}", result.message());
        assert!(placement_unchanged(&placement_row(&f, f.root)));
    }

    /// Only the person whose console it is concludes, demotes or archives
    /// it: another person is refused, and so is the console's own
    /// performer for archive. The person does all three from any context.
    #[tokio::test]
    async fn only_its_person_concludes_demotes_or_archives_the_console() {
        let f = placement_fixture().await;
        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &bob).await;
            assert!(!result.is_ok(), "bob may not {verb} amy's console: {}", result.message());
            assert!(result.message().contains("only placement-amy"), "{}", result.message());
        }
        let mut rootbot = placement_caller(f.console, f.rootbot);
        rootbot.confirmed = true;
        let result = f.d.dispatch(&[s("context"), s("archive"), s("console")], &rootbot).await;
        assert!(!result.is_ok(), "the console's performer may not archive it: {}", result.message());
        assert!(placement_unchanged(&placement_row(&f, f.console)), "a refusal changes nothing");

        let promoted = f.d.dispatch(&[s("context"), s("promote"), s("console")], &bob).await;
        assert!(promoted.is_ok(), "another person may still promote the console: {}", promoted.message());

        let mut amy = placement_caller(f.lane, f.amy);
        amy.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &amy).await;
            assert!(result.is_ok(), "amy may {verb} her console from a lane: {}", result.message());
        }
        assert!(placement_row(&f, f.console).is_archived());
        assert_eq!(f.d.kernel_db().lock().get_character(f.amy).unwrap().unwrap().console_ctx, None, "the archive cleared the pointer");
    }

    /// Demoting past the rim into archive still refuses root consoles.
    #[tokio::test]
    async fn the_demote_step_that_archives_refuses_a_root_console() {
        let f = placement_fixture().await;
        let amy = placement_caller(f.lane, f.amy);
        let mut confirmed = amy.clone();
        confirmed.confirmed = true;
        for (target, id) in [("amy", f.root), ("bob", f.bob_root)] {
            let demoted = f.d.dispatch(&[s("context"), s("demote"), s(target)], &amy).await;
            assert!(demoted.is_ok() && demoted.message().contains("demoted"), "{}", demoted.message());
            for caller in [&amy, &confirmed] {
                let refused = f.d.dispatch(&[s("context"), s("demote"), s(target)], caller).await;
                assert!(matches!(refused, KjResult::Err(_)), "demote must not archive root console {target}: {refused:?}");
                assert!(
                    refused.message().contains(&format!("{target} is a root console"))
                        && refused.message().contains(&format!("kj context rotate {target}")),
                    "the refusal is archive's: {}", refused.message()
                );
                assert!(!placement_row(&f, id).is_archived(), "{target} stays live");
            }
        }
        let db = f.d.kernel_db().lock();
        assert_eq!(db.get_character(f.amy).unwrap().unwrap().root_ctx, Some(f.root));
        assert_eq!(db.get_character(f.bob).unwrap().unwrap().root_ctx, Some(f.bob_root));
    }

    /// Retiring a person clears their sheet pointers so another person can
    /// archive their former console.
    #[tokio::test]
    async fn another_person_archives_the_console_of_a_retired_person() {
        let f = placement_fixture().await;
        let hub = f.d.ensure_mcp_hub(f.amy).unwrap();
        // Only a live person retires a person.
        let mut retire = test_caller();
        retire.actor_id = f.bob;
        retire.confirmed = true;
        let retired = f.d.dispatch(&[s("character"), s("retire"), s("placement-amy")], &retire).await;
        assert!(retired.is_ok(), "{}", retired.message());
        let sheet = f.d.kernel_db().lock().get_character(f.amy).unwrap().unwrap();
        assert_eq!((sheet.console_ctx, sheet.mcp_hub_ctx, sheet.root_ctx), (None, None, None), "retirement clears the pointers");
        assert!(!placement_row(&f, f.console).is_archived(), "banto performs the console, so retirement leaves it");
        assert!(!placement_row(&f, hub).is_archived(), "the hub has no performer, so retirement leaves it");

        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("console")], &bob).await;
        assert!(archived.is_ok(), "another person archives the former console: {}", archived.message());
        assert!(placement_row(&f, f.console).is_archived());
    }

    /// A senpai cycle refuses and names the cycle rather than treating it as
    /// having no live root.
    #[tokio::test]
    async fn a_person_does_not_archive_a_context_in_a_senpai_cycle() {
        let f = placement_fixture().await;
        let [x, y] = ["loop-x", "loop-y"].map(|label| register_context(&f.d, Some(label), Some(f.elsewhere), f.bob));
        {
            let mut db = f.d.kernel_db().lock();
            for context in [x, y] {
                db.update_performer(context, Some(f.coder)).unwrap();
            }
            let conn = db.conn_for_test_mut();
            for (context, senpai) in [(x, y), (y, x)] {
                conn.execute(
                    "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                    rusqlite::params![senpai.as_bytes().to_vec(), context.as_bytes().to_vec()],
                ).unwrap();
            }
        }
        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        let result = f.d.dispatch(&[s("context"), s("archive"), s("loop-x")], &bob).await;
        let KjResult::Err(message) = result else { panic!("a senpai cycle refuses the archive, got {result:?}") };
        assert!(message.contains("cycle"), "the refusal names the cycle: {message}");
        assert!(!placement_row(&f, x).is_archived(), "the context stays live");
    }

    /// A console whose sheet points to a retired owner can be demoted,
    /// concluded, and archived by another live person (model seats still refused).
    #[tokio::test]
    async fn a_console_whose_person_is_retired_is_placed_by_any_person() {
        let f = placement_fixture().await;
        {
            let db = f.d.kernel_db().lock();
            db.retire_character(f.amy, 2).unwrap();
            db.set_character_console_ctx(f.amy, Some(f.console)).unwrap();
        }
        let banto = placement_caller(f.seat, f.banto);
        let refused = f.d.dispatch(&[s("context"), s("demote"), s("console")], &banto).await;
        assert!(!refused.is_ok(), "a model seat still may not demote the console: {}", refused.message());

        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &bob).await;
            assert!(result.is_ok(), "bob may {verb} a console whose person is retired: {}", result.message());
        }
        assert!(placement_row(&f, f.console).is_archived());
    }

    /// Two sheets pointing to the same console refuse and name both sheets.
    #[tokio::test]
    async fn a_console_two_sheets_name_refuses_naming_both() {
        let f = placement_fixture().await;
        f.d.kernel_db().lock().conn_for_test_mut().execute(
            "UPDATE characters SET console_ctx = ?1 WHERE principal_id = ?2",
            rusqlite::params![f.console.as_bytes().to_vec(), f.bob.as_bytes().to_vec()],
        ).unwrap();
        let mut amy = placement_caller(f.lane, f.amy);
        amy.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &amy).await;
            assert!(!result.is_ok(), "two owners refuse {verb}: {}", result.message());
            assert!(
                result.message().contains("placement-amy") && result.message().contains("placement-bob"),
                "the refusal names both sheets: {}", result.message()
            );
        }
        assert!(placement_unchanged(&placement_row(&f, f.console)));
    }

    /// An MCP hub cannot be archived while live sessions have it as their parent.
    #[tokio::test]
    async fn an_mcp_hub_with_live_sessions_is_not_archived() {
        let f = placement_fixture().await;
        let hub = f.d.ensure_mcp_hub(f.amy).unwrap();
        let session = register_context(&f.d, Some("mcp-session"), Some(hub), f.amy);
        f.d.kernel_db().lock().update_performer(session, Some(f.coder)).unwrap();
        let mut amy = placement_caller(f.root, f.amy);
        amy.confirmed = true;
        for verb in ["archive", "demote"] {
            if verb == "demote" {
                let demoted = f.d.dispatch(&[s("context"), s("demote"), s("mcp/placement-amy")], &amy).await;
                assert!(demoted.is_ok(), "{}", demoted.message());
            }
            let refused = f.d.dispatch(&[s("context"), s(verb), s("mcp/placement-amy")], &amy).await;
            assert!(matches!(refused, KjResult::Err(_)), "{verb} must not archive a hub with live sessions: {refused:?}");
            assert!(refused.message().contains("mcp-session"), "the refusal names the session: {}", refused.message());
            assert!(!placement_row(&f, hub).is_archived());
        }

        let ended = f.d.dispatch(&[s("context"), s("archive"), s("mcp-session")], &amy).await;
        assert!(ended.is_ok(), "{}", ended.message());
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("mcp/placement-amy")], &amy).await;
        assert!(archived.is_ok(), "a hub with no live session archives: {}", archived.message());
        assert_eq!(f.d.kernel_db().lock().get_character(f.amy).unwrap().unwrap().mcp_hub_ctx, None);
    }

    /// The demote step that archives a context latches like
    /// `kj context archive`: without `--confirm` nothing changes and no
    /// archive lifecycle runs; with it the context is archived. The latch
    /// holds for a privileged caller too.
    #[tokio::test]
    async fn context_demote_latches_the_step_that_archives() {
        let f = placement_fixture().await;
        install_archive_script(&f.d, f.lane, "true").await;
        let mut banto = placement_caller(f.seat, f.banto);
        let demoted = f.d.dispatch(&[s("context"), s("demote"), s("lane")], &banto).await;
        assert!(demoted.is_ok() && demoted.message().contains("demoted"), "{}", demoted.message());

        let mut privileged = banto.clone();
        privileged.privileged = true;
        for caller in [&banto, &privileged] {
            let latched = f.d.dispatch(&[s("context"), s("demote"), s("lane")], caller).await;
            assert!(latched.is_latch(), "archiving needs --confirm: {latched:?}");
            assert!(latched.message().contains("--confirm") && latched.message().contains("archive"), "{}", latched.message());
            assert!(!placement_row(&f, f.lane).is_archived());
            assert!(!archive_lifecycle_ran(&f.d, f.lane), "a latched demote runs no archive lifecycle");
        }

        banto.confirmed = true;
        let archived = f.d.dispatch(&[s("context"), s("demote"), s("lane")], &banto).await;
        assert!(archived.is_ok() && archived.message().contains("archived"), "{}", archived.message());
        assert!(placement_row(&f, f.lane).is_archived());
    }

    /// Demoting a console into archive checks ownership before running its
    /// archive lifecycle.
    #[tokio::test]
    async fn the_demote_step_that_archives_a_console_checks_its_owner_before_the_lifecycle() {
        let f = placement_fixture().await;
        install_archive_script(&f.d, f.console, "true").await;
        let amy = placement_caller(f.lane, f.amy);
        let demoted = f.d.dispatch(&[s("context"), s("demote"), s("console")], &amy).await;
        assert!(demoted.is_ok() && demoted.message().contains("demoted"), "{}", demoted.message());

        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        let refused = f.d.dispatch(&[s("context"), s("demote"), s("console")], &bob).await;
        let KjResult::Err(message) = refused else { panic!("expected a refusal, got {refused:?}") };
        assert!(message.contains("only placement-amy"), "{message}");
        assert!(!archive_lifecycle_ran(&f.d, f.console), "the refusal ran no archive lifecycle");
        assert!(!placement_row(&f, f.console).is_archived());
    }

    #[tokio::test]
    async fn context_promote_surfaces_the_ring_full_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let c = caller_with_context(register_context(&d, Some("steward"), None, principal));

        for i in 0..10 {
            register_context(&d, Some(&format!("seat-{i}")), None, principal);
            let result = d
                .dispatch(&[s("context"), s("promote"), s(&format!("seat-{i}"))], &c)
                .await;
            assert!(result.is_ok(), "seat {i} promote failed: {}", result.message());
        }

        register_context(&d, Some("overflow"), None, principal);
        let result = d
            .dispatch(&[s("context"), s("promote"), s("overflow")], &c)
            .await;
        assert!(!result.is_ok(), "11th promote should fail");
        assert!(
            result.message().contains("active ring full"),
            "the Validation message should surface through the verb: {}",
            result.message()
        );
    }

    /// Demoting past the rim archives through the `archive` lifecycle.
    #[tokio::test]
    async fn context_demote_past_the_rim_runs_the_archive_lifecycle() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("outward"), Some(parent), principal);
        let c = confirmed_caller(parent);
        let demoted = d.dispatch(&[s("context"), s("demote"), s("outward")], &c).await;
        assert!(demoted.is_ok(), "{}", demoted.message());
        assert!(!archive_lifecycle_ran(&d, target), "a demote that does not archive runs no archive lifecycle");
        let archived = d.dispatch(&[s("context"), s("demote"), s("outward")], &c).await;
        assert!(archived.is_ok() && archived.message().contains("archived"), "{}", archived.message());
        assert!(archive_lifecycle_ran(&d, target), "the archive lifecycle ran before demote archived it");
    }

    #[tokio::test]
    async fn context_demote_on_archived_errors_loudly() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("gone"), Some(parent), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("gone")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        // Reachable only by full id (fuzzy resolution skips archived), and
        // the ladder has nothing further out to step to.
        let result = d
            .dispatch(&[s("context"), s("demote"), target.to_string()], &c)
            .await;
        assert!(!result.is_ok(), "demote of an archived context must error");
        assert!(
            result.message().contains("cannot demote an archived context"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn context_promote_resurrects_an_archived_context_by_full_id() {
        // Promote is the resurrection door. Fuzzy resolution can't reach an
        // archived context (label lookups walk the active set), so the full
        // id is the handle — and the drift router must come back Live, or
        // sessions would still see the context as dead.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("lazarus"), Some(parent), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("archive"), s("lazarus")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        // The label no longer resolves (archived is outside the fuzzy set)…
        let result = d
            .dispatch(&[s("context"), s("promote"), s("lazarus")], &c)
            .await;
        assert!(
            !result.is_ok(),
            "label of an archived context should not resolve: {}",
            result.message()
        );

        // …but the full id resurrects.
        let result = d
            .dispatch(&[s("context"), s("promote"), target.to_string()], &c)
            .await;
        assert!(result.is_ok(), "resurrect failed: {}", result.message());
        assert!(
            result.message().contains("resurrected"),
            "msg: {}",
            result.message()
        );

        {
            let db = d.kernel_db().lock();
            let row = db.get_context(target).unwrap().unwrap();
            assert_eq!(row.archived_at, None);
            assert!(row.promoted_at.is_some());
        }

        let router = d.drift_router().read();
        let h = router.get(target).expect("still registered");
        assert_eq!(
            h.state,
            kaijutsu_types::ContextState::Live,
            "resurrection must reverse archive's drift-router sync"
        );
    }

    #[tokio::test]
    async fn context_promote_resurrects_a_concluded_context_as_concluded() {
        // Conclusion is orthogonal to placement: a resurrected concluded
        // context comes back Concluded (seated for review), not Live.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("reviewed"), Some(parent), principal);

        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d
            .dispatch(&[s("context"), s("conclude"), s("reviewed")], &c)
            .await;
        assert!(result.is_ok(), "conclude failed: {}", result.message());
        let result = d
            .dispatch(&[s("context"), s("archive"), s("reviewed")], &c)
            .await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        let result = d
            .dispatch(&[s("context"), s("promote"), target.to_string()], &c)
            .await;
        assert!(result.is_ok(), "resurrect failed: {}", result.message());

        {
            let db = d.kernel_db().lock();
            let row = db.get_context(target).unwrap().unwrap();
            assert_eq!(row.archived_at, None);
            assert!(row.concluded_at.is_some(), "resurrection must not un-conclude");
            assert!(row.promoted_at.is_some());
        }

        let router = d.drift_router().read();
        let h = router.get(target).expect("still registered");
        assert_eq!(h.state, kaijutsu_types::ContextState::Concluded);
    }

    #[tokio::test]
    async fn contexts_retain_history_instead_of_supporting_removal() {
        let d = test_dispatcher_persistent().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("retained"), Some(parent), principal);
        d.block_store().create_document(target, kaijutsu_types::DocKind::Conversation, None).unwrap();
        let block = d.block_store().insert_block_as(target, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "retained history", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        let caller = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        for verb in ["remove", "rm"] {
            let result = d.dispatch(&[s("context"), s(verb), target.to_hex()], &caller).await;
            assert!(!result.is_ok(), "{verb} must not delete contexts");
            assert!(result.message().contains("unrecognized subcommand"), "{}", result.message());
        }
        let archived = d.dispatch(&[s("context"), s("archive"), target.to_hex()], &caller).await;
        assert!(archived.is_ok(), "{}", archived.message());
        assert!(d.kernel_db().lock().get_context(target).unwrap().unwrap().is_archived());
        let deleted = d.dispatch(&[s("doc"), s("delete"), target.to_hex()], &caller).await;
        assert!(!deleted.is_ok(), "document deletion must not bypass context retention");
        assert!(deleted.message().contains("archive"), "{}", deleted.message());
        assert_eq!(d.block_store().get_block_snapshot(target, &block).unwrap().unwrap().content, "retained history");
        assert_eq!(d.kernel_db().lock().get_context(target).unwrap().unwrap().forked_from, Some(parent));
        let db = d.kernel_db().clone();
        let workspace = db.lock().get_or_create_default_workspace(principal).unwrap();
        let restored = crate::block_store::BlockStore::with_db(db, workspace, principal);
        restored.load_from_db().unwrap();
        assert_eq!(restored.get_block_snapshot(target, &block).unwrap().unwrap().content, "retained history");
    }

    #[tokio::test]
    async fn context_set_cwd() {
        let d = wired_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);
        mount_scratch_work(&d).await;

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("set"), s("."), s("--cwd"), s("/scratch/work")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "set --cwd failed: {}", result.message());
        assert!(
            result.message().contains("cwd="),
            "msg: {}",
            result.message()
        );

        let db = d.kernel_db().lock();
        let shell = db.get_context_shell(ctx).unwrap().unwrap();
        assert_eq!(shell.cwd, Some("/scratch/work".into()));
    }

    /// A dispatcher registered as its own `Arc`, which a contextual shell
    /// needs: `--cwd` is checked through one, the way `cd` resolves it.
    async fn wired_dispatcher() -> std::sync::Arc<crate::kj::KjDispatcher> {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d
    }

    /// `/scratch/work` is a directory and `/scratch/file` is a file, on the
    /// kernel mount table.
    async fn mount_scratch_work(d: &crate::kj::KjDispatcher) {
        use crate::vfs::VfsOps;
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/scratch/work"), 0o755).await.unwrap();
        d.kernel().vfs().write_all(std::path::Path::new("/scratch/file"), b"x").await.unwrap();
    }

    #[tokio::test]
    async fn context_set_cwd_refuses_a_path_that_is_not_a_directory() {
        let d = wired_dispatcher().await;
        let ctx = register_context(&d, Some("target"), None, PrincipalId::new());
        mount_scratch_work(&d).await;
        let c = caller_with_context(ctx);
        for path in ["/scratch/missing", "/scratch/file", "scratch/work"] {
            let result = d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s(path)], &c).await;
            assert!(!result.is_ok(), "set --cwd {path} must refuse: {}", result.message());
            assert!(result.message().contains(path), "the refusal names {path}: {}", result.message());
        }
        assert!(d.kernel_db().lock().get_context_shell(ctx).unwrap().is_none(), "a refused cwd writes nothing");
    }

    #[tokio::test]
    async fn context_create_cwd_refuses_a_missing_directory_before_creating() {
        let d = wired_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        mount_scratch_work(&d).await;
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("lost"), s("--cwd"), s("/scratch/missing")], &c).await;
        assert!(!result.is_ok(), "create --cwd on a missing directory must refuse: {}", result.message());
        assert!(result.message().contains("kj context create: --cwd '/scratch/missing'"), "clients match this refusal: {}", result.message());
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().len(), before, "no context is created");

        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("found"), s("--cwd"), s("/scratch/work")], &c).await;
        assert!(result.is_ok(), "create --cwd on a directory succeeds: {}", result.message());
    }

    /// `--cwd-optional` decides when the create runs: a directory the kernel
    /// cannot use is dropped, the context takes the caller's cwd, and the
    /// result says why in its message and its `cwd_refused` data.
    #[test]
    fn context_create_cwd_optional_drops_a_directory_the_kernel_cannot_use() {
        crate::on_rc_thread(context_create_cwd_optional_drops_a_directory_the_kernel_cannot_use_body);
    }

    async fn context_create_cwd_optional_drops_a_directory_the_kernel_cannot_use_body() {
        let d = wired_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        mount_scratch_work(&d).await;
        let c = caller_with_context(parent);
        crate::kj::test_helpers::seed_test_performer(&d.kernel_db().lock());
        crate::kj::test_helpers::give_character(&d, &c);
        let cwd_of = |id: ContextId| d.kernel_db().lock().get_context_shell(id).unwrap().and_then(|shell| shell.cwd);
        let create = |label: &'static str, cwd: &'static str| {
            let d = d.clone();
            let c = c.clone();
            async move {
                d.dispatch(&[s("context"), s("create"), s(crate::kj::test_helpers::TEST_PERFORMER), s("--name"), s(label), s("--cwd"), s(cwd), s("--cwd-optional")], &c).await
            }
        };

        let result = create("lost", "/scratch/missing").await;
        let KjResult::Ok { message, data: Some(data), .. } = &result else {
            panic!("--cwd-optional creates without a missing directory: {}", result.message());
        };
        let refused = data["cwd_refused"].as_str().expect("the result carries the refusal");
        assert!(refused.contains("'/scratch/missing'"), "the refusal names the directory: {refused}");
        assert!(message.contains(refused), "the message says why too: {message}");
        let lost = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        assert_eq!(cwd_of(lost), None, "the parent has no cwd to inherit");

        let result = create("found", "/scratch/work").await;
        let KjResult::Ok { data: Some(data), .. } = &result else { panic!("{}", result.message()) };
        assert!(data["cwd_refused"].is_null(), "a usable directory is not refused: {data}");
        let found = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
        assert_eq!(cwd_of(found).as_deref(), Some("/scratch/work"));

        let result = d.dispatch(&[s("context"), s("create"), s(crate::kj::test_helpers::TEST_PERFORMER), s("--name"), s("bare"), s("--cwd-optional")], &c).await;
        assert!(!result.is_ok(), "--cwd-optional needs --cwd: {}", result.message());
    }

    /// `/` is accepted as a cwd, and every command that leaves a context
    /// there says so in its output. Another directory draws no warning.
    #[test]
    fn a_root_cwd_is_accepted_with_a_warning() {
        crate::on_rc_thread(a_root_cwd_is_accepted_with_a_warning_body);
    }

    async fn a_root_cwd_is_accepted_with_a_warning_body() {
        let d = wired_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        mount_scratch_work(&d).await;
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        let warns = |message: &str, ctx: ContextId| message.contains(&format!(
            "\nwarning: context {short} has cwd /, which is almost always a mistake; \
             set its work tree with `kj context set {short} --cwd DIR`", short = ctx.short()));

        let result = d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s("/")], &c).await;
        assert!(result.is_ok() && warns(result.message(), parent), "set --cwd /: {}", result.message());
        let result = d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s("/scratch/work")], &c).await;
        assert!(result.is_ok() && !result.message().contains("warning"), "set --cwd DIR: {}", result.message());

        for (label, argv) in [
            ("explicit", vec![s("context"), s("create"), s("kohai-tester"), s("--name"), s("explicit"), s("--cwd"), s("/")]),
            ("inherited", vec![s("context"), s("create"), s("kohai-tester"), s("--name"), s("inherited")]),
        ] {
            if label == "inherited" {
                d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s("/")], &c).await;
            }
            let result = d.dispatch(&argv, &c).await;
            assert!(result.is_ok(), "{label}: {}", result.message());
            let child = d.kernel_db().lock().find_context_by_label(label).unwrap().unwrap().context_id;
            assert!(warns(result.message(), child), "{label}: {}", result.message());
            assert_eq!(d.kernel_db().lock().get_context_shell(child).unwrap().unwrap().cwd.as_deref(), Some("/"));
        }
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("worked"), s("--cwd"), s("/scratch/work")], &c).await;
        assert!(result.is_ok() && !result.message().contains("warning"), "create --cwd DIR: {}", result.message());
    }

    #[tokio::test]
    async fn context_set_env() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[
                    s("context"),
                    s("set"),
                    s("."),
                    s("--env"),
                    s("RUST_LOG=debug"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "set --env failed: {}", result.message());
        assert!(
            result.message().contains("env RUST_LOG=debug"),
            "msg: {}",
            result.message()
        );

        let db = d.kernel_db().lock();
        let env = db.get_context_env(ctx).unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].key, "RUST_LOG");
        assert_eq!(env[0].value, "debug");
    }

    /// `--env` repeats: every KEY=VALUE given lands as a row. A single
    /// `Option<String>` field kept only the last one and dropped the rest
    /// without a word, which is how a seat created with
    /// `--env KJ_CHARACTER=banto --env ROTATED_FROM=console` came up nameless.
    #[tokio::test]
    async fn context_set_env_repeated_keeps_every_pair() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);
        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("set"), s("."), s("--env"), s("FIRST=1"), s("--env"), s("SECOND=2")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "set --env twice failed: {}", result.message());
        let db = d.kernel_db().lock();
        let mut env: Vec<(String, String)> = db
            .get_context_env(ctx)
            .unwrap()
            .into_iter()
            .map(|v| (v.key, v.value))
            .collect();
        env.sort();
        assert_eq!(
            env,
            vec![("FIRST".to_string(), "1".to_string()), ("SECOND".to_string(), "2".to_string())],
            "both --env pairs must be stored"
        );
    }

    #[tokio::test]
    async fn context_set_env_bad_format() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("set"), s("."), s("--env"), s("NOEQUALS")],
                &c,
            )
            .await;
        assert!(
            !result.is_ok(),
            "should fail without =: {}",
            result.message()
        );
        assert!(
            result.message().contains("KEY=VALUE"),
            "msg: {}",
            result.message()
        );
    }

    /// `KEY=VALUE` shape passes the upfront check, but a key that can never
    /// become a shell identifier must still be refused — at the durable
    /// write (`kernel_db.rs::validate_env_key`), not merely at the next
    /// shell materialization. Falsifies the bug this closes: before that
    /// write-time check existed, this same command stored the row and only
    /// failed later, inside `apply_context_config`'s `export`.
    #[tokio::test]
    async fn context_set_env_rejects_key_that_is_not_a_shell_identifier() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("set"), s("."), s("--env"), s("1BAD=x")],
                &c,
            )
            .await;
        assert!(
            matches!(result, KjResult::Err(_)),
            "a key starting with a digit must be refused, got {result:?}"
        );
        assert!(
            result.message().contains("1BAD"),
            "error must name the offending key: {}",
            result.message()
        );

        let db = d.kernel_db().lock();
        assert!(
            db.get_context_env(ctx).unwrap().is_empty(),
            "a rejected key must never reach the durable table"
        );
    }

    #[tokio::test]
    async fn context_unset_env() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);

        // Set env var first
        {
            let db = d.kernel_db().lock();
            db.set_context_env(ctx, "FOO", "bar").unwrap();
        }

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("unset"), s("."), s("--env"), s("FOO")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "unset failed: {}", result.message());
        assert!(
            result.message().contains("unset env FOO"),
            "msg: {}",
            result.message()
        );

        // Verify it's gone
        let db = d.kernel_db().lock();
        let env = db.get_context_env(ctx).unwrap();
        assert!(env.is_empty());
    }

    #[tokio::test]
    async fn context_unset_env_missing() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("target"), None, principal);

        let c = caller_with_context(ctx);
        let result = d
            .dispatch(
                &[s("context"), s("unset"), s("."), s("--env"), s("NOPE")],
                &c,
            )
            .await;
        assert!(
            !result.is_ok(),
            "should error for missing var: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn context_info_shows_shell_config() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("enriched"), None, principal);

        // Set shell config and env
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: ctx,
                cwd: Some("/home/user/project".into()),
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
            db.set_context_env(ctx, "RUST_LOG", "debug").unwrap();
        }

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("Cwd:"), "should show cwd: {msg}");
        assert!(
            msg.contains("/home/user/project"),
            "should show cwd path: {msg}"
        );
        assert!(msg.contains("Env:"), "should show env: {msg}");
        assert!(msg.contains("RUST_LOG=debug"), "should show env var: {msg}");
    }

    /// `kj context info` text and `--json` renders agree on `cwd` whether set
    /// or unset.
    #[tokio::test]
    async fn context_info_json_cwd_matches_human_render() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();

        // Case 1: cwd set — the exact shape of the original bug report.
        let with_cwd = register_context(&d, Some("cwd-set"), None, principal);
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: with_cwd,
                cwd: Some("/home/atobey/kaijutsu".into()),
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
        let c = caller_with_context(with_cwd);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        let msg = result.message().to_string();
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(
                    v["cwd"].as_str(),
                    Some("/home/atobey/kaijutsu"),
                    "data.cwd must carry the configured path, not null: {v:?}"
                );
                assert!(
                    msg.contains("Cwd:     /home/atobey/kaijutsu"),
                    "human text must show the same cwd data.cwd reports: {msg}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }

        // Case 2: no shell row at all — both renders must agree it's absent
        // (omitted from text, null in JSON), not one showing stale data.
        let no_cwd = register_context(&d, Some("cwd-unset"), None, principal);
        let c2 = caller_with_context(no_cwd);
        let result2 = d.dispatch(&[s("context"), s("info")], &c2).await;
        assert!(result2.is_ok(), "info failed: {}", result2.message());
        let msg2 = result2.message().to_string();
        match result2 {
            KjResult::Ok { data: Some(v), .. } => {
                assert!(
                    v["cwd"].is_null(),
                    "data.cwd must be null when no shell row exists: {v:?}"
                );
                assert!(
                    !msg2.contains("Cwd:"),
                    "human text must omit Cwd: when data.cwd is null: {msg2}"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    fn record_turn(d: &crate::kj::KjDispatcher, ctx: kaijutsu_types::ContextId, input: u64, at: i64) -> kaijutsu_types::TurnId {
        let db = d.kernel_db().lock();
        let turn_id = kaijutsu_types::TurnId::new();
        db.begin_turn(&crate::TurnStart {
            turn_id, context_id: ctx, performer: PrincipalId::new(),
            role: "coder".into(), provider: "deepseek".into(), model: "deepseek-flash".into(),
            started_at: at,
        }).unwrap();
        db.add_turn_usage(turn_id, crate::RawUsage { input, output: 3, cache_read: 7, cache_write: 0, cache_write_1h: 0, reasoning: 1 }).unwrap();
        db.finish_turn(turn_id, at + 5, "end_turn").unwrap();
        turn_id
    }

    /// `kj context info` totals the context's turns, and `kj context turns`
    /// lists them newest first with the model and role that answered.
    #[tokio::test]
    async fn context_info_totals_turns_and_turns_lists_them() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("spender"), None, PrincipalId::new());
        let c = caller_with_context(ctx);
        let none = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(none.message().contains("\nTurns:   0"), "{}", none.message());

        let first = record_turn(&d, ctx, 100, 1_000);
        let second = record_turn(&d, ctx, 250, 2_000);
        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(info.message().contains("\nTurns:   2 (2 calls): 350 in, 6 out, cache read 14, write 0, reasoning 2"),
            "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info carries a record") };
        assert_eq!(data["turns"]["turns"], 2);
        assert_eq!(data["turns"]["input_tokens"], 350);

        let listed = d.dispatch(&[s("context"), s("turns")], &c).await;
        assert!(listed.is_ok(), "{}", listed.message());
        let msg = listed.message();
        assert!(msg.find(&second.short()).unwrap() < msg.find(&first.short()).unwrap(), "newest first: {msg}");
        assert!(msg.contains("deepseek/deepseek-flash") && msg.contains("(role coder)")
            && msg.contains("end_turn"), "{msg}");
        let KjResult::Ok { data: Some(data), .. } = &listed else { panic!("turns carries a record") };
        assert_eq!(data.as_array().unwrap().len(), 2);
        assert_eq!(data[0]["turn_id"], second.to_hex());

        let one = d.dispatch(&[s("context"), s("turns"), s("--limit"), s("1")], &c).await;
        let KjResult::Ok { data: Some(data), .. } = &one else { panic!("turns carries a record") };
        assert_eq!(data.as_array().unwrap().len(), 1);
    }

    /// `kj context info` says what the context's turns cost: a price makes a
    /// dollar figure, a turn with no price is counted apart and called
    /// unknown, and a context with no calls says nothing about cost.
    #[tokio::test]
    async fn context_info_says_what_the_turns_cost_and_what_has_no_price() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        let ctx = register_context(&d, Some("pricey"), None, PrincipalId::new());
        let c = caller_with_context(ctx);
        let none = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(!none.message().contains("Cost:"), "{}", none.message());

        let run = |provider: &str, at: i64, input: u64| {
            let db = d.kernel_db().lock();
            let turn_id = kaijutsu_types::TurnId::new();
            db.begin_turn(&crate::TurnStart {
                turn_id, context_id: ctx, performer: PrincipalId::new(),
                role: "coder".into(), provider: provider.into(), model: "m".into(), started_at: at,
            }).unwrap();
            db.add_turn_usage(turn_id, crate::RawUsage { input, output: 0, ..Default::default() }).unwrap();
        };
        run("anthropic", 1_000, 1_000_000);
        let unknown = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(unknown.message().contains("\nCost:    unknown (1 call has no price"), "{}", unknown.message());
        let KjResult::Ok { data: Some(data), .. } = &unknown else { panic!("info carries a record") };
        assert_eq!(data["cost"]["priced_calls"], 0);
        assert_eq!(data["cost"]["unpriced_calls"], 1);
        assert!(data["cost"]["micros"].is_null(), "an unknown cost is null, not zero: {data}");

        let set = d.dispatch(&[s("price"), s("set"), s("anthropic/m"), s("--input"), s("2"), s("--output"), s("10"), s("--from"), s("500")], &test_caller()).await;
        assert!(set.is_ok(), "{}", set.message());
        run("anthropic", 2_000, 1_000_000);
        run("ollama", 3_000, 1_000_000);
        let partial = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(partial.message().contains("\nCost:    at least $4.00 (2 calls priced, 1 call has no price"), "{}", partial.message());
        let KjResult::Ok { data: Some(data), .. } = &partial else { panic!("info carries a record") };
        assert_eq!(data["cost"]["micros"], 4_000_000);
        assert_eq!(data["cost"]["priced_calls"], 2);
        assert_eq!(data["cost"]["unpriced_calls"], 1);
    }

    /// A tool price alone makes the cost known: a turn whose model has no
    /// price still shows the priced searches as a dollar figure, not "unknown".
    #[tokio::test]
    async fn a_tool_price_alone_reads_as_a_known_cost() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        let ctx = register_context(&d, Some("tool-only"), None, PrincipalId::new());
        let c = caller_with_context(ctx);
        {
            let db = d.kernel_db().lock();
            let turn_id = kaijutsu_types::TurnId::new();
            db.begin_turn(&crate::TurnStart {
                turn_id, context_id: ctx, performer: PrincipalId::new(),
                role: "coder".into(), provider: "anthropic".into(), model: "unpriced".into(), started_at: 2_000,
            }).unwrap();
            db.add_turn_tool_uses(turn_id, &[("web_search", 3)]).unwrap();
            db.finish_turn(turn_id, 2_001, "end_turn").unwrap();
        }
        let set = d.dispatch(&[s("price"), s("set-tool"), s("anthropic"), s("web_search"), s("--per-call"), s("0.01"), s("--from"), s("500")], &test_caller()).await;
        assert!(set.is_ok(), "{}", set.message());
        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info carries a record") };
        assert_eq!(data["cost"]["micros"], 30_000, "{data}");
        assert_eq!(data["cost"]["priced_calls"], 3);
        assert_eq!(data["cost"]["unpriced_calls"], 0);
        assert!(info.message().contains("\nCost:    $0.030 (3 calls priced)"), "{}", info.message());
    }

    /// Provider-billed tool uses show per turn and in the context totals, and
    /// a use with no tool price counts as a call with no price rather than
    /// reading as free; a tool price makes it a dollar figure.
    #[tokio::test]
    async fn tool_uses_show_in_turns_and_info_and_price_the_cost() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        let ctx = register_context(&d, Some("searcher"), None, PrincipalId::new());
        let c = caller_with_context(ctx);
        let plain = record_turn(&d, ctx, 10, 1_000);
        let turn = {
            let db = d.kernel_db().lock();
            let turn_id = kaijutsu_types::TurnId::new();
            db.begin_turn(&crate::TurnStart {
                turn_id, context_id: ctx, performer: PrincipalId::new(),
                role: "coder".into(), provider: "anthropic".into(), model: "m".into(), started_at: 2_000,
            }).unwrap();
            db.add_turn_usage(turn_id, crate::RawUsage::default()).unwrap();
            db.add_turn_tool_uses(turn_id, &[("web_search", 3), ("web_extractor", 1)]).unwrap();
            turn_id
        };
        let set = d.dispatch(&[s("price"), s("set"), s("anthropic/m"), s("--free"), s("--from"), s("500")], &test_caller()).await;
        assert!(set.is_ok(), "{}", set.message());

        let listed = d.dispatch(&[s("context"), s("turns")], &c).await;
        let KjResult::Ok { data: Some(data), .. } = &listed else { panic!("turns carries a record") };
        let line = listed.message().lines().find(|l| l.starts_with(&turn.short())).expect("the tool turn is listed").to_string();
        assert!(line.ends_with(", tools web_extractor 1, web_search 3"), "{line}");
        let plain_line = listed.message().lines().find(|l| l.starts_with(&plain.short())).unwrap().to_string();
        assert!(!plain_line.contains("tools"), "a turn with no tool use says nothing: {plain_line}");
        let records = data.as_array().unwrap();
        let of = |id: kaijutsu_types::TurnId| records.iter().find(|r| r["turn_id"] == id.to_hex()).unwrap();
        assert_eq!(of(turn)["tool_uses"], serde_json::json!({ "web_extractor": 1, "web_search": 3 }));
        assert_eq!(of(plain)["tool_uses"], serde_json::json!({}));

        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(info.message().contains("\nTools:   web_extractor 1, web_search 3"), "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info carries a record") };
        assert_eq!(data["tool_uses"], serde_json::json!({ "web_extractor": 1, "web_search": 3 }));
        // The deepseek turn has no price and the free anthropic turn is
        // priced; the 4 tool uses have no price, so the cost is a floor.
        assert_eq!(data["cost"]["priced_calls"], 1);
        assert_eq!(data["cost"]["unpriced_calls"], 5, "1 model call and 4 tool uses: {data}");
        assert!(info.message().contains("at least $0.000 (1 call priced, 5 calls have no price"), "{}", info.message());

        let set = d.dispatch(&[s("price"), s("set-tool"), s("anthropic"), s("web_search"), s("--per-call"), s("0.01"), s("--from"), s("500")], &test_caller()).await;
        assert!(set.is_ok(), "{}", set.message());
        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info carries a record") };
        assert_eq!(data["cost"]["priced_calls"], 4, "1 model call and 3 searches: {data}");
        assert_eq!(data["cost"]["unpriced_calls"], 2, "web_extractor still has no price: {data}");
        assert_eq!(data["cost"]["micros"], 30_000);
    }

    /// `kj context info --json`'s `usage` field is the token-usage gauge's
    /// public surface — an app-side gauge is built against this shape, so it
    /// needs to expose exactly the persisted `ContextUsageRow`, both in the
    /// human text and the structured `data` record.
    #[tokio::test]
    async fn context_info_shows_usage() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("usage-ctx"), None, principal);

        {
            let db = d.kernel_db().lock();
            db.set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                input_tokens: 1234,
                output_tokens: 567,
                cache_read_tokens: 800,
                cache_write_tokens: 100,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        let msg = result.message();
        assert!(msg.contains("Tokens:"), "should show usage line: {msg}");
        assert!(msg.contains("1234"), "should show input tokens: {msg}");
        assert!(msg.contains("567"), "should show output tokens: {msg}");

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let usage = &v["usage"];
                assert_eq!(usage["provider"], "anthropic");
                assert_eq!(usage["model"], "claude-sonnet-4-6");
                assert_eq!(usage["input_tokens"], 1234);
                assert_eq!(usage["output_tokens"], 567);
                assert_eq!(usage["total_tokens"], 1234 + 567);
                assert_eq!(usage["cache_read_tokens"], 800);
                assert_eq!(usage["cache_write_tokens"], 100);
            }
            other => panic!("expected Ok with usage data, got {other:?}"),
        }
    }

    /// A context that never completed an LLM call must show `usage: null` —
    /// honest absence, never a fabricated zero (which would be
    /// indistinguishable from "measured and genuinely empty").
    #[tokio::test]
    async fn context_info_usage_null_when_absent() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("no-usage-ctx"), None, principal);

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        assert!(
            !result.message().contains("Tokens:"),
            "no usage line without a recorded call: {}",
            result.message()
        );

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert!(v["usage"].is_null(), "usage must be null, got {v}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A model with no configured context window must return `null` for
    /// `context_window` and `context_used_pct` rather than a guessed denominator.
    #[tokio::test]
    async fn context_info_usage_pct_null_when_window_unconfigured() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("usage-no-window"), None, principal);

        {
            let db = d.kernel_db().lock();
            db.set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider: "anthropic".into(),
                model: "claude-sonnet-4-20250514".into(),
                input_tokens: 1000,
                output_tokens: 200,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
        // No provider_configs registered at all — `LlmRegistry::context_window_for`
        // must resolve `None`, never a guessed default.

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        assert!(
            result.message().contains("window unknown"),
            "human text must say the window is unknown, not print a guessed pct: {}",
            result.message()
        );

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let usage = &v["usage"];
                assert!(
                    usage["context_window"].is_null(),
                    "context_window must be null, got {usage}"
                );
                assert!(
                    usage["context_used_pct"].is_null(),
                    "context_used_pct must be null when the window is unknown — a non-null \
                     percentage here would mean someone divided by a fabricated denominator, \
                     got {usage}"
                );
            }
            other => panic!("expected Ok with usage data, got {other:?}"),
        }
    }

    /// `kj context info` reports the model from the context's slots in both
    /// text and JSON.
    #[tokio::test]
    async fn context_info_data_carries_the_slots_model() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context_with_model(&d, Some("resolved-ctx"), None, principal, &["model"]);

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        assert!(
            result.message().contains("Model:    mock/mock-model"),
            "human text must show the bound model: {}",
            result.message()
        );
        assert!(!result.message().contains("Cast:"), "no cast label is stored: {}", result.message());

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                assert_eq!(v["resolved_backend"], "mock");
                assert_eq!(v["resolved_model"], "mock-model");
                assert!(v.get("cast_label").is_none(), "no cast label is stored: {v}");
                assert!(v["model_absent"].is_null(), "{v}");
                assert!(v.get("resolved_source").is_none(), "no resolver tier remains: {v}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A context with no `model` slot or no performer reports why in `info`.
    #[tokio::test]
    async fn context_info_says_why_the_context_has_no_model() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let bare = register_context(&d, Some("unbound-ctx"), None, principal);
        let c = caller_with_context(bare);
        let result = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(result.is_ok(), "info failed: {}", result.message());
        match result {
            KjResult::Ok { data: Some(v), message, .. } => {
                assert!(v["resolved_backend"].is_null() && v["resolved_model"].is_null(), "got {v}");
                assert!(v["model_absent"].as_str().unwrap().contains("no performer"), "got {v}");
                assert!(message.contains("runs no model"), "{message}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }

        let slotless = register_context_with_model(&d, Some("slotless-ctx"), None, PrincipalId::new(), &["distill"]);
        let result = d.dispatch(&[s("context"), s("info")], &caller_with_context(slotless)).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let line = v["model_absent"].as_str().expect("a reason");
                assert!(line.contains("has no model: ") && line.contains("`kj character model set model-"), "{line}");
                assert!(line.contains("<backend>/<model>`, then `kj context rotate`"), "{line}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// A context made before its performer had a model names rotation (not
    /// `kj character model set`); distillation refuses the same way.
    #[tokio::test]
    async fn a_context_made_before_its_character_had_a_model_names_its_rotation() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let early = register_context_with_model(&d, Some("early-ctx"), None, principal, &[]);
        d.block_store().create_document(early, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                early, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        d.kernel_db().lock().seed_test_slots(principal, "mock", "mock-model", &["model"]).unwrap();

        let result = d.dispatch(&[s("context"), s("info")], &caller_with_context(early)).await;
        let KjResult::Ok { data: Some(v), .. } = &result else { panic!("{result:?}") };
        let line = v["model_absent"].as_str().expect("a reason");
        assert!(line.contains("early-ctx") && line.contains("made before"), "{line}");
        assert!(line.contains("`kj context rotate early-ctx`"), "{line}");
        assert!(!line.contains("kj character model set"), "the character has a model: {line}");

        let fork = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &caller_with_context(early)).await;
        assert!(!fork.is_ok(), "{}", fork.message());
        let msg = fork.message();
        assert!(msg.contains("cannot distill") && msg.contains("made before"), "{msg}");
        assert!(msg.contains("`kj context rotate early-ctx`") && !msg.contains("kj character model set"), "{msg}");
    }

    /// A `distill` slot on a council server without `max_tokens` refuses
    /// distillation before sending a request.
    #[tokio::test]
    async fn a_distill_slot_on_a_council_server_with_no_max_tokens_refuses_naming_the_fix() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_model(&d, Some("council-distill"), None, principal, &[]);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                source, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        let name = {
            let db = d.kernel_db().lock();
            let nagaya = db.upsert_backend(&crate::kernel_db::BackendRow {
                backend_id: kaijutsu_types::BackendId::new(), name: s("nagaya"), kind: s("council"), base_url: None,
                api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
                idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
            }).unwrap();
            db.conn_for_ledger().execute(
                "INSERT INTO context_slots (context_id, role, backend_id, model) VALUES (?1, 'distill', ?2, 'gemma')",
                rusqlite::params![source.as_bytes().to_vec(), nagaya.backend_id.as_bytes().to_vec()],
            ).unwrap();
            db.get_character(principal).unwrap().unwrap().name
        };
        let fork = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &caller_with_context(source)).await;
        assert!(!fork.is_ok(), "{}", fork.message());
        let msg = fork.message();
        assert!(msg.contains("cannot distill") && msg.contains("has no max_tokens"), "{msg}");
        assert!(msg.contains(&format!("`kj character slot set {name} distill nagaya/gemma --max-tokens <n>`")), "{msg}");
    }
    /// The flip side: once `LlmRegistry::context_window_for` resolves a real
    /// window (mirroring how it's populated from the backend model metadata in
    /// production), `kj context info --json` must compute the percentage
    /// kernel-side from the LAST call's fill — not fabricate it, not leave it
    /// null, and not clamp a result over 100% (this project's standing
    /// preference against unnecessary clamping — a context genuinely over its
    /// window is a fact worth surfacing as-is).
    #[tokio::test]
    async fn context_info_usage_pct_computed_when_window_known() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let _ = PrincipalId::new();

        // A 100_000-token window on a "mock/big-model" pair — chosen so the
        // fill fractions below (25%, 200%) are exactly representable in
        // binary floating point, ruling out an epsilon-fudged assertion. The
        // window reaches a context through its slot, copied from the
        // model's row when the binding is written.
        let with_window = |label: &str| {
            let character = PrincipalId::new();
            {
                let db = d.kernel_db().lock();
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: character, name: format!("windowed-{label}"), created_at: 0,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
                db.seed_test_slots(character, "mock", "big-model", &["model"]).unwrap();
                let backend = db.get_backend_by_name("mock").unwrap().unwrap();
                db.set_backend_model(&crate::kernel_db::BackendModelRow {
                    backend_id: backend.backend_id,
                    model_id: "big-model".into(),
                    context_window: Some(100_000),
                    extra: None,
                    tunables: Default::default(),
                    embedding_profile: None,
                }).unwrap();
            }
            let context = register_context(&d, Some(label), None, character);
            d.kernel_db().lock().assign_stand_in_character(context, character).unwrap();
            context
        };

        // Comfortably under the window: 20_000 + 5_000 = 25_000 / 100_000 = 25%.
        let ctx_under = with_window("usage-window-under");
        {
            let db = d.kernel_db().lock();
            db.set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx_under,
                provider: "mock".into(),
                model: "big-model".into(),
                input_tokens: 20_000,
                output_tokens: 5_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
        let c_under = caller_with_context(ctx_under);
        let result_under = d.dispatch(&[s("context"), s("info")], &c_under).await;
        assert!(result_under.is_ok(), "info failed: {}", result_under.message());
        assert!(
            result_under.message().contains("100000 window"),
            "human text should show the resolved window: {}",
            result_under.message()
        );
        match result_under {
            KjResult::Ok { data: Some(v), .. } => {
                let usage = &v["usage"];
                assert_eq!(usage["context_window"], 100_000);
                assert_eq!(usage["context_used_pct"], 25.0);
            }
            other => panic!("expected Ok with usage data, got {other:?}"),
        }

        // Past the window: 150_000 + 50_000 = 200_000 / 100_000 = 200% — must
        // be reported as 200, not clamped to 100.
        let ctx_over = with_window("usage-window-over");
        {
            let db = d.kernel_db().lock();
            db.set_context_usage(&crate::kernel_db::ContextUsageRow {
                context_id: ctx_over,
                provider: "mock".into(),
                model: "big-model".into(),
                input_tokens: 150_000,
                output_tokens: 50_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cache_ttl_secs: 0,
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
        let c_over = caller_with_context(ctx_over);
        let result_over = d.dispatch(&[s("context"), s("info")], &c_over).await;
        assert!(result_over.is_ok(), "info failed: {}", result_over.message());
        match result_over {
            KjResult::Ok { data: Some(v), .. } => {
                let usage = &v["usage"];
                assert_eq!(usage["context_window"], 100_000);
                assert_eq!(
                    usage["context_used_pct"], 200.0,
                    "over-100% usage must be reported as-is, never clamped"
                );
            }
            other => panic!("expected Ok with usage data, got {other:?}"),
        }
    }

    // ── Track D: slots on the context ──────────────────────────────────

    #[tokio::test]
    async fn context_info_and_list_surface_the_model() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let target = register_context_with_model(&d, Some("staffed"), None, principal, &["model"]);
        let c = caller_with_context(target);

        let info = d.dispatch(&[s("context"), s("info")], &c).await;
        assert!(info.is_ok());
        assert!(info.message().contains("Model:    mock/mock-model"), "info: {}", info.message());

        let list = d.dispatch(&[s("context"), s("list")], &c).await;
        assert!(list.is_ok());
        assert!(list.message().contains("mock/mock-model"), "list: {}", list.message());
        assert!(!list.message().contains("[cast:"), "no cast label is shown: {}", list.message());
    }
    /// `kj context create <character>` copies the character's model.
    #[tokio::test]
    async fn context_create_copies_the_model_for_any_type() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("staffing-parent"), None, principal);
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        let performer = d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap().principal_id;
        d.kernel_db().lock().seed_test_slots(performer, "mock", "mock-model", &["model"]).unwrap();

        let create = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("staffed-child")], &c)
            .await;
        assert!(create.is_ok(), "create failed: {}", create.message());
        assert!(!create.message().contains("has no model"), "a slot exists, so nothing is reported: {}", create.message());

        let child = d.kernel_db().lock().find_context_by_label("staffed-child").unwrap().unwrap().context_id;
        let info = d.dispatch(&[s("context"), s("info")], &caller_with_context(child)).await;
        assert!(info.message().contains("Model:    mock/mock-model"), "info: {}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("info returns structured data: {info:?}") };
        assert_eq!(data["resolved_model"], "mock-model", "info json: {data}");

        // Another type runs the same model.
        let coder = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("coder-child")], &c)
            .await;
        assert!(coder.is_ok(), "create failed: {}", coder.message());
        assert!(!coder.message().contains("has no model"), "{}", coder.message());
        let child = d.kernel_db().lock().find_context_by_label("coder-child").unwrap().unwrap().context_id;
        assert_eq!(d.kernel_db().lock().context_slot(child, "model").unwrap().unwrap().model, "mock-model");
    }

    /// `create` copies the character's `model` slot, and later `character model
    /// set` updates do not affect existing contexts.
    #[tokio::test]
    async fn a_character_model_serves_the_type_and_moves_no_running_context() {
        let d = test_dispatcher().await;
        {
            let db = d.kernel_db().lock();
            crate::test_backends::example_backends(&db);
        }
        d.reload_llm_registry().await.unwrap();
        let parent = register_context(&d, Some("model-parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        let set = |model: &'static str| {
            vec![
                s("character"), s("model"), s("set"), s("kohai-tester"), s(&format!("anthropic/{model}")),
                s("--max-tokens"), s("4096"),
            ]
        };
        let r = d.dispatch(&set("claude-opus-5"), &c).await;
        assert!(r.is_ok(), "{}", r.message());

        let create = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("modeled")], &c)
            .await;
        assert!(create.is_ok(), "{}", create.message());
        assert!(!create.message().contains("has no model"), "{}", create.message());
        let modeled = d.kernel_db().lock().find_context_by_label("modeled").unwrap().unwrap().context_id;
        let model_of = |ctx: ContextId| match crate::model_resolution::context_model(&d.kernel_db().lock(), ctx).unwrap() {
            crate::model_resolution::ContextModelLookup::Model(m) => m.model,
            other => panic!("expected a model, got {other:?}"),
        };
        assert_eq!(model_of(modeled), "claude-opus-5");
        assert!(d.kernel_db().lock().context_slot(modeled, "distill").unwrap().is_some(), "distill takes the model too");

        let r = d.dispatch(&set("claude-haiku-4-5"), &c).await;
        assert!(r.is_ok(), "{}", r.message());
        assert_eq!(model_of(modeled), "claude-opus-5", "a model edit moves no running context");

        let later = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("later")], &c)
            .await;
        assert!(later.is_ok(), "{}", later.message());
        let later = d.kernel_db().lock().find_context_by_label("later").unwrap().unwrap().context_id;
        assert_eq!(model_of(later), "claude-haiku-4-5", "a context made after the edit copies the new model");
    }

    /// An MCP session (a context bound to an agent session) brings its own
    /// model, so create and info omit the missing-model notice; contexts
    /// under other parents show it.
    #[tokio::test]
    async fn an_mcp_session_with_no_model_prints_no_notice() {
        let d = test_dispatcher().await;
        let hub = register_context(&d, Some("mcp-hub"), None, PrincipalId::new());
        let elsewhere = register_context(&d, Some("elsewhere"), None, PrincipalId::new());
        crate::kj::test_helpers::register_root_context(&d);
        let amy = test_reviewer_principal();
        d.kernel_db().lock().set_character_mcp_hub_ctx(amy, Some(hub)).unwrap();
        let c = caller_with_context(hub);
        crate::kj::test_helpers::give_character(&d, &c);
        let performer = rc_performer(&d, "mcp");
        let create = d
            .dispatch(&[s("context"), s("create"), s(&performer), s("--name"), s("session")], &c)
            .await;
        assert!(create.is_ok(), "{}", create.message());
        let ctx = d.kernel_db().lock().find_context_by_label("session").unwrap().unwrap().context_id;
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().forked_from, Some(hub));
        let unbound = d.dispatch(&[s("context"), s("info")], &caller_with_context(ctx)).await;
        assert!(unbound.message().contains("has no model"), "a child of the hub that no binding names: {}", unbound.message());
        d.kernel_db().lock().upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: s("claude-code"), session_id: s("sess"), subagent_id: s(""), subagent_type: None, context_id: ctx, created_at: 0,
        }).unwrap();
        let info = d.dispatch(&[s("context"), s("info")], &caller_with_context(ctx)).await;
        assert!(!info.message().contains("has no model"), "{}", info.message());

        let stray = d
            .dispatch(
                &[s("context"), s("create"), s(&performer), s("--name"), s("stray"), s("--parent"), elsewhere.to_hex()],
                &c,
            )
            .await;
        assert!(stray.is_ok(), "{}", stray.message());
        assert!(stray.message().contains("has no model"), "{}", stray.message());
    }

    /// A character with no model says so at create, naming the fix.
    #[tokio::test]
    async fn context_create_says_when_the_character_has_no_slot() {
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("slotless-parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        let create = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("slotless-child")], &c)
            .await;
        assert!(create.is_ok(), "create failed: {}", create.message());
        assert!(
            create.message().contains(
                "has no model: kohai-tester has no model; `kj character model set kohai-tester <backend>/<model>`, then `kj context rotate`"
            ),
            "{}", create.message()
        );
    }

    /// `--model`, `-m` and `--cast` are gone from `kj context create`, and
    /// `--model`, `--cast` from `kj context set` and `unset`: a model comes
    /// from the character's slots, copied when its context character is written.
    #[tokio::test]
    async fn the_model_and_cast_flags_are_gone_from_create_set_and_unset() {
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("flag-parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        for argv in [
            vec![s("context"), s("create"), s("kohai-tester"), s("--name"), s("a"), s("--model"), s("x")],
            vec![s("context"), s("create"), s("kohai-tester"), s("--name"), s("a"), s("-m"), s("x")],
            vec![s("context"), s("create"), s("kohai-tester"), s("--name"), s("a"), s("--cast"), s("x")],
            vec![s("context"), s("set"), s("--model"), s("x")],
            vec![s("context"), s("set"), s("--cast"), s("x")],
            vec![s("context"), s("unset"), s("--model")],
            vec![s("context"), s("unset"), s("--cast")],
        ] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "{argv:?} must be refused");
            assert!(result.message().contains("unexpected argument"), "{argv:?}: {}", result.message());
        }
        assert!(d.kernel_db().lock().find_context_by_label("a").unwrap().is_none());
    }
    #[tokio::test]
    async fn context_create_name_alias() {
        // `--name` / `-n` is accepted as an alias for the positional label,
        // matching `kj fork`.
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("aliased")], &c)
            .await;
        assert!(result.is_ok(), "create --name failed: {}", result.message());

        let db = d.kernel_db().lock();
        assert!(
            db.resolve_context("aliased").is_ok(),
            "context created via --name should resolve by label"
        );
    }

    #[tokio::test]
    async fn context_create_with_cwd_and_env() {
        let d = wired_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        mount_scratch_work(&d).await;

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);
        let result = d
            .dispatch(
                &[
                    s("context"), s("create"), s("kohai-tester"), s("--name"), s("kid"), s("--cwd"), s("/scratch/work"), s("--env"), s("RUST_LOG=debug")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let id = {
            let db = d.kernel_db().lock();
            db.resolve_context("kid").expect("kid should exist")
        };
        let db = d.kernel_db().lock();
        let shell = db.get_context_shell(id).unwrap().unwrap();
        assert_eq!(shell.cwd, Some("/scratch/work".into()));
        // The coder create lifecycle adds CARGO_TARGET_DIR beside it.
        let env = db.get_context_env(id).unwrap();
        let rust_log: Vec<_> = env.iter().filter(|row| row.key == "RUST_LOG").collect();
        assert_eq!(rust_log.len(), 1, "{env:?}");
        assert_eq!(rust_log[0].value, "debug");
    }

    fn set_cwd(d: &crate::kj::KjDispatcher, context: ContextId, cwd: &str) {
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: context, cwd: Some(cwd.into()), updated_at: 0,
        }).unwrap();
    }

    fn cwd_of(d: &crate::kj::KjDispatcher, label: &str) -> Option<String> {
        let db = d.kernel_db().lock();
        let id = db.resolve_context(label).unwrap_or_else(|e| panic!("{label} should exist: {e}"));
        db.get_context_shell(id).unwrap().and_then(|shell| shell.cwd)
    }

    /// A create without `--cwd` starts where the caller stands, as `kj fork`
    /// does; `--cwd` names another directory. The caller's context is the
    /// source even when `--parent` places the new context elsewhere.
    #[test]
    fn context_create_inherits_the_callers_cwd() {
        crate::on_rc_thread(context_create_inherits_the_callers_cwd_body);
    }

    async fn context_create_inherits_the_callers_cwd_body() {
        let d = wired_dispatcher().await;
        let principal = PrincipalId::new();
        let caller = register_context(&d, Some("caller"), None, principal);
        let elsewhere = register_context(&d, Some("elsewhere"), None, principal);
        mount_scratch_work(&d).await;
        set_cwd(&d, caller, "/scratch/work");
        set_cwd(&d, elsewhere, "/scratch");
        let c = caller_with_context(caller);
        crate::kj::test_helpers::give_character(&d, &c);

        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kid")], &c).await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert_eq!(cwd_of(&d, "kid").as_deref(), Some("/scratch/work"));
        assert!(result.message().contains("cwd=/scratch/work"), "the result names the cwd: {}", result.message());

        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("placed"), s("--parent"), s("elsewhere")], &c).await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert_eq!(cwd_of(&d, "placed").as_deref(), Some("/scratch/work"), "the caller's cwd, not the parent's");

        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("named"), s("--cwd"), s("/scratch")], &c).await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert_eq!(cwd_of(&d, "named").as_deref(), Some("/scratch"));
    }

    /// `--cwd` accepts what `cd` enters, including the shell's own
    /// `/v/docs`, which is not on the kernel mount table, and a create from
    /// such a context inherits it.
    #[tokio::test]
    async fn context_cwd_accepts_what_cd_enters() {
        let d = wired_dispatcher().await;
        let caller = register_context(&d, Some("caller"), None, PrincipalId::new());
        let c = caller_with_context(caller);
        crate::kj::test_helpers::give_character(&d, &c);
        let result = d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s("/v/docs")], &c).await;
        assert!(result.is_ok(), "set --cwd /v/docs: {}", result.message());
        assert_eq!(cwd_of(&d, "caller").as_deref(), Some("/v/docs"));
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kid")], &c).await;
        assert!(result.is_ok(), "create from a /v/docs cwd: {}", result.message());
        assert_eq!(cwd_of(&d, "kid").as_deref(), Some("/v/docs"));
    }

    #[tokio::test]
    async fn context_create_from_a_context_without_a_cwd_sets_none() {
        let d = test_dispatcher().await;
        let caller = register_context(&d, Some("caller"), None, PrincipalId::new());
        let creator = caller_with_context(caller);
        crate::kj::test_helpers::give_character(&d, &creator);
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kid")], &creator).await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert_eq!(cwd_of(&d, "kid"), None);
    }

    /// An inherited cwd that no longer resolves refuses the create and
    /// names `--cwd`, rather than creating a context in a missing directory.
    #[tokio::test]
    async fn context_create_refuses_an_inherited_cwd_that_is_gone() {
        let d = wired_dispatcher().await;
        let caller = register_context(&d, Some("caller"), None, PrincipalId::new());
        mount_scratch_work(&d).await;
        set_cwd(&d, caller, "/scratch/gone");
        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        let creator = caller_with_context(caller);
        crate::kj::test_helpers::give_character(&d, &creator);
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("kid")], &creator).await;
        assert!(!result.is_ok(), "an unavailable inherited cwd must refuse: {}", result.message());
        assert!(result.message().contains("current context's cwd '/scratch/gone'") && result.message().contains("--cwd DIR"), "msg: {}", result.message());
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().len(), before, "no context is created");
    }

    /// `kj context create` starts a new context with an empty egress list.
    #[tokio::test]
    async fn context_create_starts_with_an_empty_egress_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("egress-create-parent"), None, principal);

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("egress-create-kid")], &c)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let id = {
            let db = d.kernel_db().lock();
            db.resolve_context("egress-create-kid").expect("kid should exist")
        };
        assert!(d.kernel_db().lock().list_context_egress(id).unwrap().is_empty());
    }

    /// A `coder` context's rc `create` lifecycle can widen its egress list
    /// when invoked by an authorized creator (`solo` root), and the context's
    /// shell builds `curl` with that list.
    #[test]
    fn a_create_script_may_open_egress_on_the_context_it_creates() {
        crate::on_rc_thread(a_create_script_may_open_egress_on_the_context_it_creates_body);
    }

    async fn a_create_script_may_open_egress_on_the_context_it_creates_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let solo = PrincipalId::new();
        let coder = PrincipalId::new();
        for (principal_id, name, root) in [(solo, "solo", true), (coder, "kohai", false)] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(if root { "person" } else { name }.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root,
            }).unwrap();
        }
        let root = register_context(&d, Some("solo"), None, solo);
        d.kernel_db().lock().assign_test_review(root, Some(solo), None).unwrap();
        install_rc_script_file(
            &d,
            "/config/rc/kohai/create/S50-egress.kai",
            "set -e\nkj context set . --egress-allow '*'\n",
        )
        .await;

        let solo_call = crate::kj::KjCaller {
            principal_id: solo, actor_id: solo, reviewer_id: None, context_id: Some(root),
            session_id: kaijutsu_types::SessionId::new(), confirmed: false, rc_depth: 0, privileged: false,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let created = d
            .dispatch(&[s("context"), s("create"), s("kohai"), s("--name"), s("bench")], &solo_call)
            .await;
        assert!(created.is_ok(), "{}", created.message());
        let kid = d.kernel_db().lock().resolve_context("bench").expect("the coder context exists");
        assert_eq!(d.kernel_db().lock().lineage_root(kid).unwrap(), solo, "solo is the new context's lineage root");

        let errors: Vec<String> = d
            .block_store()
            .block_snapshots(kid)
            .unwrap()
            .into_iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Error)
            .map(|b| b.content)
            .collect();
        assert!(
            !errors.iter().any(|e| e.contains("S50-egress")),
            "the egress script must run without an error block: {errors:#?}"
        );
        assert_eq!(d.kernel_db().lock().list_context_egress(kid).unwrap(), vec!["*".to_string()]);

        let info = d.dispatch(&[s("context"), s("info"), s("bench")], &solo_call).await;
        assert!(info.is_ok(), "{}", info.message());
        assert!(info.message().contains("\nEgress:\n  *"), "kj context info shows the egress list:\n{}", info.message());

        let shell = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
            &d,
            "bench-egress",
            crate::runtime::context_shell::ShellIdentity {
                requester: solo, performer: coder, reviewer: Some(solo), context: kid,
                session: kaijutsu_types::SessionId::new(),
            },
            crate::runtime::context_shell::ShellPolicy::Agent,
            crate::runtime::context_shell::ShellCwd::Context,
            None,
            std::sync::Arc::new(crate::runtime::synthesis::NoopBlockSource),
        )
        .await
        .expect("build the coder context's shell");
        let r = shell
            .execute_with_options("curl --max-time 5 https://kaijutsu-egress-probe.invalid/", kaish_kernel::ExecuteOptions::default())
            .await
            .unwrap();
        assert!(!r.ok(), "an .invalid name never resolves: {}", r.err);
        assert!(
            !r.err.contains("egress allowlist"),
            "curl must get past the egress check and fail later: {}",
            r.err
        );
    }

    #[test]
    fn context_create_musician_arms_the_beat() {
        crate::on_rc_thread(context_create_musician_arms_the_beat_body);
    }

    async fn context_create_musician_arms_the_beat_body() {
        // A musician created via `kj` MUST arm the beat scheduler. The OODA Act
        // (ABC→cell→MIDI) never fires for an un-armed context and
        // `kj transport play` is silently ignored ("play on un-armed context").
        // The arm is now driven by the musician's `create/` rc
        // (`S20-arm.kai` → `kj transport arm`), NOT a Rust `== "musician"` branch
        // — so this exercises the rc end-to-end: `set_self_arc` is required for
        // `kj`-inside-rc to resolve (else the rc kaish falls back to bare kaish
        // and the arm command never fires). A non-musician runs no arm rc.
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);

        // Own the only beat ingress so we can observe what create sends. Dispatch
        // now AWAITs the scheduler's ack, so stub a replier that acks Ok and
        // forwards each command for inspection — else create's arm rc would hang.
        let (tx, mut ingress) =
            tokio::sync::mpsc::unbounded_channel::<crate::hyoushigi::BeatRequest>();
        assert!(d.kernel().set_beat_ingress(tx), "test owns the ingress");
        let (cmd_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(req) = ingress.recv().await {
                match req {
                    crate::hyoushigi::BeatRequest::Command { command, reply } => {
                        let _ = cmd_tx.send(command);
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(None));
                        }
                    }
                    crate::hyoushigi::BeatRequest::Snapshot { reply } => {
                        let _ = reply.send(Vec::new());
                    }
                    // The stub holds no attachments; a capture commit refuses.
                    crate::hyoushigi::BeatRequest::CommitCapture { reply, .. } => {
                        let _ = reply.send(Err("beat stub: no tracks".into()));
                    }
                    // Fire-and-forget; the stub has no clocks to slave.
                    crate::hyoushigi::BeatRequest::ClockEstimate { .. } => {}
                }
            }
        });

        let c = caller_with_context(parent);

        crate::kj::test_helpers::give_character(&d, &c);

        // Default type: no beat command.
        let r = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("plain")], &c)
            .await;
        assert!(r.is_ok(), "default create failed: {}", r.message());
        assert!(
            rx.try_recv().is_err(),
            "a non-musician context must not arm the beat"
        );

        // Musician type: arms, with a track derived from the label.
        let r = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "musician")), s("--name"), s("bassline")],
                &c,
            )
            .await;
        assert!(r.is_ok(), "musician create failed: {}", r.message());

        let id = {
            let db = d.kernel_db().lock();
            db.resolve_context("bassline").expect("bassline exists")
        };
        let expected_track = kaijutsu_types::TrackId::new("bassline")
            .ok()
            .or_else(|| kaijutsu_types::TrackId::slugify("bassline"))
            .expect("bassline yields a valid track");
        match rx.recv().await {
            Some(crate::hyoushigi::BeatCommand::Attach {
                context_id, track, ..
            }) => {
                assert_eq!(context_id, id, "attaches the musician we just created");
                assert_eq!(track, expected_track, "track derives from the label");
            }
            other => panic!("musician create must send BeatCommand::Attach, got {other:?}"),
        }
    }

    /// `kj context list` must emit a JSON array of resolver-friendly handles
    /// (labels preferred, short-id fallback) so kaish for-loops iterate them.
    #[tokio::test]
    async fn context_list_emits_handle_array() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let _alpha = register_context(&d, Some("alpha"), None, principal);
        let unlabeled = register_context(&d, None, None, principal);
        let caller = caller_with_context(unlabeled);

        let result = d.dispatch(&[s("context"), s("list")], &caller).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let arr = v.as_array().expect("data must be a JSON array");
                let handles: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                assert!(
                    handles.contains(&"alpha"),
                    "labeled context should appear by label: {handles:?}"
                );
                let full_hex = unlabeled.to_hex();
                assert!(
                    handles.iter().any(|h| *h == full_hex),
                    "unlabeled context should fall back to full hex ({full_hex}): {handles:?}",
                );
                assert!(
                    !handles.iter().any(|h| *h == unlabeled.short()),
                    "must NOT use short prefix when full hex is required: {handles:?}",
                );
            }
            other => panic!("expected Ok with array data, got {other:?}"),
        }
    }

    // ── kj context prompt ─────────────────────────────────────────────

    /// The banto stance names its senpai from `kj context info` and points
    /// reports at `kj drift push .senpai`.
    #[test]
    fn banto_stance_names_its_senpai_from_the_kernel_fact() {
        crate::on_rc_thread(banto_stance_names_its_senpai_from_the_kernel_fact_body);
    }

    async fn banto_stance_names_its_senpai_from_the_kernel_fact_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("senpai-seat"), None, principal);
        let create_caller = caller_with_context(parent);
        let banto = PrincipalId::new();
        for (principal_id, name, dir) in [(create_caller.actor_id, "sensei", "kohai"), (banto, "banto", "banto")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: s(name), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        d.kernel_db().lock().update_performer(parent, Some(create_caller.actor_id)).unwrap();
        let create = d
            .dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("banto-seat")], &create_caller)
            .await;
        assert!(create.is_ok(), "create failed: {}", create.message());
        let ctx = d.kernel_db().lock().resolve_context("banto-seat").expect("banto-seat exists");
        let result = d.dispatch(&[s("context"), s("prompt"), ctx.to_hex()], &caller_with_context(ctx)).await;
        assert!(result.is_ok(), "prompt failed: {}", result.message());
        let flat = result.message().split_whitespace().collect::<Vec<_>>().join(" ");
        // The stance sends reports up through `.senpai`; the turn-start
        // `<situation>` it points to names the senpai (context_info tests).
        for said in [
            "You are banto.",
            "`<situation>` records your context, performer, model, and senpai at turn start.",
            "kj drift push .senpai",
        ] {
            assert!(flat.contains(said), "banto stance is missing {said:?}: {flat}");
        }
    }

    #[tokio::test]
    async fn system_prompt_read_failure_reaches_preview() {
        let d = test_dispatcher().await;
        let context_id = register_context(&d, Some("missing-document"), None, PrincipalId::new());
        let result = d.dispatch(&[s("context"), s("prompt")], &caller_with_context(context_id)).await;
        assert!(!result.is_ok(), "{}", result.message());
        assert!(result.message().contains("instruction blocks"), "{}", result.message());
    }

    /// rc directories choose their prompt sections through rc. The opted-in
    /// coder gets the shared base before its role section; musician, which has
    /// no link, gets none. A legacy kernel config file must affect neither.
    // Creating a coder runs its create rc; use the production rc stack.
    #[test]
    fn context_prompt_uses_rc_owned_sections() {
        crate::on_rc_thread(context_prompt_uses_rc_owned_sections_body);
    }

    async fn context_prompt_uses_rc_owned_sections_body() {
        use crate::vfs::VfsOps;

        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new("/config/kernel/system.md"),
                b"LEGACY-KERNEL-PROMPT-MUST-NOT-APPEAR",
            )
            .await
            .expect("write legacy kernel prompt sentinel");
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let create_caller = caller_with_context(parent);

        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: create_caller.actor_id, name: s("amy"), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().assign_stand_in_character(parent, create_caller.actor_id).unwrap();

        let create = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "kohai")), s("--name"), s("c1")],
                &create_caller,
            )
            .await;
        assert!(create.is_ok(), "create failed: {}", create.message());
        let ctx = {
            let db = d.kernel_db().lock();
            db.resolve_context("c1").expect("c1 should exist")
        };

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("prompt")], &c).await;
        assert!(result.is_ok(), "prompt failed: {}", result.message());
        let msg = result.message();

        let coder_stance = crate::seed_scripts::seed_body("/config/rc/kohai/create/S00-stance.md")
            .expect("coder stance seed")
            .trim();
        assert_eq!(
            msg.match_indices(coder_stance).count(),
            1,
            "the coder receives its stance exactly once: {msg}"
        );
        assert!(
            !msg.contains("LEGACY-KERNEL-PROMPT-MUST-NOT-APPEAR"),
            "the old /config/kernel/system.md input must be ignored: {msg}"
        );

        // Order is the rc sort order: coder S00-stance, then the situation.
        let rc_pos = msg.find(coder_stance).expect("rc present");
        let situation_pos = msg.find("<situation>").expect("situation present");
        assert!(
            rc_pos < situation_pos,
            "expected role -> situation order; got rc={rc_pos}, situation={situation_pos}\nfull:\n{msg}"
        );

        let create = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "musician")), s("--name"), s("m1")],
                &create_caller,
            )
            .await;
        assert!(create.is_ok(), "musician create failed: {}", create.message());
        let musician = {
            let db = d.kernel_db().lock();
            db.resolve_context("m1").expect("m1 should exist")
        };
        let result = d
            .dispatch(&[s("context"), s("prompt")], &caller_with_context(musician))
            .await;
        assert!(result.is_ok(), "musician prompt failed: {}", result.message());
        let musician_prompt = result.message();
        assert!(
            !musician_prompt.contains(coder_stance),
            "the musician receives no coder stance: {musician_prompt}"
        );
        let musician_stance =
            crate::seed_scripts::seed_body("/config/rc/musician/create/S00-stance.md")
                .expect("musician stance seed")
                .trim();
        assert!(
            musician_prompt.contains(musician_stance),
            "musician's own role section is still present: {musician_prompt}"
        );
    }

    /// Rc source files are read when a lifecycle runs. Editing an rc source body
    /// changes a later create, never the already-authored instruction blocks
    /// in an existing context.
    // Creating a coder runs its create rc; use the production rc stack.
    #[test]
    fn rc_source_edit_applies_only_to_later_lifecycle_runs() {
        crate::on_rc_thread(rc_source_edit_applies_only_to_later_lifecycle_runs_body);
    }

    async fn rc_source_edit_applies_only_to_later_lifecycle_runs_body() {
        use crate::vfs::VfsOps;

        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let caller = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &caller);

        let create = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "kohai")), s("--name"), s("before")],
                &caller,
            )
            .await;
        assert!(create.is_ok(), "first create failed: {}", create.message());
        let before = {
            let db = d.kernel_db().lock();
            db.resolve_context("before").expect("before context")
        };
        let before_sections = d
            .block_store()
            .block_snapshots(before)
            .map(|blocks| crate::llm::extract_system_prompt_sections(&blocks))
            .expect("before snapshots");
        let coder_stance = crate::seed_scripts::seed_body("/config/rc/kohai/create/S00-stance.md")
            .expect("coder stance seed")
            .trim();
        assert!(
            before_sections
                .iter()
                .any(|section| section.contains(coder_stance)),
            "first context must receive the seeded coder stance: {before_sections:?}"
        );

        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new("/config/rc/kohai/create/S00-stance.md"),
                b"CHANGED-STANCE-FOR-LATER-CREATE",
            )
            .await
            .expect("edit coder rc source");

        let unchanged_sections = d
            .block_store()
            .block_snapshots(before)
            .map(|blocks| crate::llm::extract_system_prompt_sections(&blocks))
            .expect("before snapshots after source edit");
        assert_eq!(
            unchanged_sections, before_sections,
            "editing an rc source must not mutate an existing context's stored sections"
        );

        let create = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "kohai")), s("--name"), s("after")],
                &caller,
            )
            .await;
        assert!(create.is_ok(), "second create failed: {}", create.message());
        let after = {
            let db = d.kernel_db().lock();
            db.resolve_context("after").expect("after context")
        };
        let after_sections = d
            .block_store()
            .block_snapshots(after)
            .map(|blocks| crate::llm::extract_system_prompt_sections(&blocks))
            .expect("after snapshots");
        assert!(
            after_sections
                .iter()
                .any(|section| section.contains("CHANGED-STANCE-FOR-LATER-CREATE")),
            "a later lifecycle run must read the edited source: {after_sections:?}"
        );
    }

    /// `<situation>` names the context's instance and senpai beside its
    /// performer (root consoles have no senpai, so no element).
    #[tokio::test]
    async fn context_prompt_situation_names_the_senpai() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let root = register_root_context(&d);
        let banto = PrincipalId::new();
        let coder = PrincipalId::new();
        for (principal_id, name) in [(banto, "banto"), (coder, "coder")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let seat = register_context(&d, Some("banto-seat"), Some(root), amy);
        let lane = register_context(&d, Some("lane"), Some(seat), amy);
        for (ctx, who) in [(seat, banto), (lane, coder)] {
            d.kernel_db().lock().update_performer(ctx, Some(who)).unwrap();
        }
        for ctx in [root, seat, lane] {
            let _ = d.block_store().create_document(ctx, crate::DocumentKind::Conversation, None);
        }
        let situation = |ctx: ContextId| {
            let d = &d;
            async move {
                let result = d.dispatch(&[s("context"), s("prompt"), ctx.to_hex()], &caller_with_context(ctx)).await;
                assert!(result.is_ok(), "prompt failed: {}", result.message());
                match result {
                    KjResult::Ok { data: Some(v), .. } => v["situation"].as_str().unwrap().to_string(),
                    other => panic!("expected data: {other:?}"),
                }
            }
        };
        let lane_situation = situation(lane).await;
        assert!(lane_situation.contains(&format!("<performer id=\"{coder}\" name=\"coder\"/>")), "{lane_situation}");
        assert!(!lane_situation.contains("<character "), "{lane_situation}");
        assert!(
            lane_situation.contains(&format!("<senpai id=\"{}\" context=\"banto-seat\" character=\"banto\"/>", seat.short())),
            "{lane_situation}"
        );
        assert!(lane_situation.contains("name=\"coder\""), "the performer stays beside it: {lane_situation}");
        assert!(!lane_situation.contains("<reviewer"), "{lane_situation}");
        let seat_situation = situation(seat).await;
        assert!(
            seat_situation.contains(&format!("<senpai id=\"{}\" context=\"amy\" character=\"amy\"/>", root.short())),
            "{seat_situation}"
        );
        let root_situation = situation(root).await;
        assert!(!root_situation.contains("<senpai"), "a root console has no senpai: {root_situation}");
        assert!(root_situation.contains(&format!("<performer id=\"{amy}\" name=\"amy\"/>")), "{root_situation}");

        // The edge is the context character's: moving it changes the fact.
        d.kernel_db().lock().set_context_senpai(lane, Some(root)).unwrap();
        let moved = situation(lane).await;
        assert!(
            moved.contains(&format!("<senpai id=\"{}\" context=\"amy\" character=\"amy\"/>", root.short())),
            "{moved}"
        );
    }

    /// `kj context info` names the context's senpai and its character; a
    /// context with no performer shows neither.
    #[tokio::test]
    async fn context_info_shows_the_senpai_of_a_context_character() {
        let d = test_dispatcher().await;
        let amy = test_reviewer_principal();
        let root = register_root_context(&d);
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: "coder".into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let lane = register_context(&d, Some("lane"), Some(root), amy);
        let fork = register_context(&d, Some("lane-fork"), Some(lane), amy);
        register_context(&d, Some("bare"), None, amy);
        {
            let db = d.kernel_db().lock();
            db.update_performer(lane, Some(coder)).unwrap();
            db.copy_context_character(lane, fork).unwrap();
        }
        let info = d.dispatch(&[s("context"), s("info"), s("lane-fork")], &caller_with_context(lane)).await;
        assert!(info.is_ok(), "{}", info.message());
        assert!(info.message().contains(&format!("Senpai: lane ({}), played by coder", lane.short())), "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("expected data") };
        assert_eq!(data["performer_name"], "coder");
        assert_eq!(data["senpai"]["character"], "coder");
        assert_eq!(data["senpai"]["context"], lane.to_hex());
        let lane_info = d.dispatch(&[s("context"), s("info"), s("lane")], &caller_with_context(lane)).await;
        let KjResult::Ok { data: Some(lane_data), .. } = &lane_info else { panic!("expected data") };
        assert_eq!(lane_data["senpai"]["character"], "amy");

        let bare_info = d.dispatch(&[s("context"), s("info"), s("bare")], &caller_with_context(lane)).await;
        assert!(!bare_info.message().contains("Senpai:"), "{}", bare_info.message());
        let KjResult::Ok { data: Some(bare_data), .. } = &bare_info else { panic!("expected data") };
        assert!(bare_data["senpai"].is_null());
        assert!(bare_info.message().contains("Performer: none"), "{}", bare_info.message());
    }

    /// `kj context info` names the performer, in the text and the JSON.
    #[tokio::test]
    async fn context_info_shows_the_performer_and_no_type() {
        let d = test_dispatcher().await;
        let performer = seed_test_performer(&d.kernel_db().lock());
        let lane = register_rooted_context(&d, Some("info-lane"), performer);
        let info = d.dispatch(&[s("context"), s("info"), s("info-lane")], &caller_with_context(lane)).await;
        assert!(info.message().contains(&format!("Performer: {TEST_PERFORMER}")), "{}", info.message());
        assert!(!info.message().contains("Type:"), "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("expected data") };
        assert_eq!(data["performer_name"], TEST_PERFORMER);
    }

    /// `--json`'s `data.prompt` must be exactly the string rendered in the
    /// human message (the header line precedes it) — no second assembly
    /// path that could quietly drift from what the human sees. Also checks
    /// the selected `rc_sections` piece the caller can inspect without
    /// re-running the assembly.
    #[tokio::test]
    async fn context_prompt_json_matches_human_render() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("promptctx"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Text,
                "You are a terse test stance.".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Markdown,
                Some(principal),
            )
            .unwrap();

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("prompt")], &c).await;
        assert!(result.is_ok(), "prompt failed: {}", result.message());
        let msg = result.message().to_string();
        assert!(
            msg.contains("promptctx"),
            "header should show the context label: {msg}"
        );

        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let prompt = v["prompt"].as_str().expect("data.prompt is a string");
                assert!(
                    msg.contains(prompt),
                    "human render must contain the exact data.prompt string;\nmsg={msg}\nprompt={prompt}"
                );
                assert_eq!(
                    v["char_count"].as_u64(),
                    Some(prompt.chars().count() as u64),
                    "char_count must match the assembled prompt, not the wrapped message"
                );

                assert!(
                    v.get("base").is_none(),
                    "the preview must not imply a kernel-wide base: {v}"
                );
                assert!(
                    prompt.starts_with("You are a terse test stance."),
                    "prompt must start with the context's selected section: {prompt}"
                );

                let rc_sections = v["rc_sections"].as_array().expect("data.rc_sections is an array");
                assert_eq!(
                    rc_sections.as_slice(),
                    &[serde_json::json!("You are a terse test stance.")],
                    "rc_sections must carry the seeded rc block content verbatim"
                );
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    /// An explicit context ref must render THAT context's prompt, not the
    /// caller's currently-joined one — the same default-to-current pattern
    /// every other `context <verb> [<ctx>]` follows (see `context_info`).
    #[tokio::test]
    async fn context_prompt_resolves_explicit_ref_not_current() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let current = register_context(&d, Some("current-ctx"), None, principal);
        let other = register_context(&d, Some("other-ctx"), None, principal);

        for (ctx, marker) in [(current, "current marker"), (other, "other marker")] {
            d.block_store()
                .create_document(ctx, crate::DocumentKind::Conversation, None)
                .unwrap();
            d.block_store()
                .insert_block_as(
                    ctx,
                    None,
                    None,
                    kaijutsu_types::Role::System,
                    kaijutsu_types::BlockKind::Text,
                    marker.to_string(),
                    kaijutsu_types::Status::Done,
                    kaijutsu_types::ContentType::Markdown,
                    Some(principal),
                )
                .unwrap();
        }

        let c = caller_with_context(current);
        let result = d
            .dispatch(&[s("context"), s("prompt"), s("other-ctx")], &c)
            .await;
        assert!(result.is_ok(), "prompt failed: {}", result.message());
        let msg = result.message();
        assert!(
            msg.contains("other marker"),
            "explicit ref must render the target context's rc section: {msg}"
        );
        assert!(
            !msg.contains("current marker"),
            "explicit ref must NOT leak the caller's current context: {msg}"
        );
    }

    /// Regression: staging half of `kj context prompt` matching the turn
    /// path. The turn path (`spawn_llm_for_prompt`) refuses a `Staging`
    /// context outright; the preview must refuse the same way instead of
    /// rendering a prompt that could never actually run.
    #[tokio::test]
    async fn context_prompt_refuses_staging_context_like_turn_path() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("stagingctx"), None, principal);
        d.block_store()
            .create_document(ctx, crate::DocumentKind::Conversation, None)
            .unwrap();
        {
            let mut drift = d.drift_router().write();
            drift.set_state(ctx, ContextState::Staging).unwrap();
        }

        let c = caller_with_context(ctx);
        let result = d.dispatch(&[s("context"), s("prompt")], &c).await;
        assert!(
            !result.is_ok(),
            "a staging context's prompt must be refused, matching the turn path: {}",
            result.message()
        );
        assert!(
            result.message().contains("staging"),
            "refusal should name staging as the reason: {}",
            result.message()
        );
    }
}

#[cfg(test)]
mod rebind_tests {
    //! `kj context rebind` — repairs contexts whose `create` rc lifecycle
    //! failed to bind a loadout (creation succeeds so Error blocks remain
    //! inspectable).

    use crate::kj::test_helpers::*;
    use kaijutsu_types::PrincipalId;

    fn s(v: &str) -> String {
        v.to_string()
    }

    /// **The decision this test exists to protect.** `rebind` must not be
    /// Operator-gated: that would put the repair behind a capability the broken
    /// context cannot hold, which is precisely the lockout it undoes. Here the
    /// caller *is* the unbound context, and the refusal it gets must be about
    /// the outcome, never about authorization.
    #[tokio::test]
    async fn rebind_is_ungated_so_an_unbound_context_can_invoke_it() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("inert"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .delete_context_binding(ctx)
            .expect("delete the binding row");

        let result = d
            .dispatch(&[s("context"), s("rebind")], &caller_with_context(ctx))
            .await;

        // This dispatcher has no rc scripts, so the repair cannot actually
        // succeed — the point is *which* failure comes back.
        let msg = result.message();
        assert!(
            !msg.contains("denied"),
            "rebind must never be capability-gated: {msg}"
        );
        assert!(
            msg.contains("still has no loadout"),
            "the refusal should report the outcome: {msg}"
        );
    }

    /// The happy path: an unbound context re-runs its `create` lifecycle and
    /// comes back bound. The rc script is what grants — the caller never picks.
    #[tokio::test]
    async fn rebind_repairs_an_unbound_context_by_rerunning_create() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc(); // .kai scripts reach the `kj` builtin through this
        // Production wiring: the broker persists `set_binding` through to
        // KernelDb, which is the authoritative store `has_usable_loadout` and
        // `require_cap` read. `test_dispatcher` leaves that handle unset, so
        // without this the rc script's `kj binding allow` would touch only the
        // in-memory cache and the repair could never be observed.
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        install_rc_script_file(
            &d,
            "/config/rc/test/create/S10-binding.kai",
            "kj binding allow operator",
        )
        .await;

        let ctx = register_context(&d, Some("broken"), None, PrincipalId::new());
        crate::kj::test_helpers::perform_with_rc_dir(&d, ctx, "test");
        d.kernel_db()
            .lock()
            .delete_context_binding(ctx)
            .expect("delete the binding row");
        assert_eq!(
            d.has_usable_loadout(ctx),
            Ok(false),
            "precondition: the context starts inert"
        );

        let result = d
            .dispatch(&[s("context"), s("rebind")], &caller_with_context(ctx))
            .await;
        let blocks: Vec<String> = d
            .block_store()
            .block_snapshots(ctx)
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.content)
            .collect();
        assert!(
            result.is_ok(),
            "rebind should repair: {} (blocks: {blocks:?})",
            result.message()
        );
        assert_eq!(
            d.has_usable_loadout(ctx),
            Ok(true),
            "the rc create lifecycle should have bound it"
        );
    }

    /// A rebind whose lifecycle binds tools but loads none has repaired
    /// nothing: every turn would still refuse.
    #[tokio::test]
    async fn rebind_does_not_report_success_for_a_binding_with_nothing_loaded() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel()
            .register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        install_rc_script_file(&d, "/config/rc/test/create/S10-binding.kai", "kj binding allow \"builtin.tool_search\"\n").await;
        let ctx = register_context(&d, Some("broken"), None, PrincipalId::new());
        crate::kj::test_helpers::perform_with_rc_dir(&d, ctx, "test");
        d.kernel_db().lock().delete_context_binding(ctx).expect("delete the binding row");

        let result = d.dispatch(&[s("context"), s("rebind")], &caller_with_context(ctx)).await;
        assert!(!result.is_ok(), "rebind must not report success: {}", result.message());
        assert!(result.message().contains("none loaded") && result.message().contains("kj tool load"), "{}", result.message());
    }

    /// Guarding on the outcome is what keeps this a repair instead of a general
    /// "re-run rc" button: `create` scripts append stances and arm beats, and
    /// are not idempotent.
    #[tokio::test]
    async fn rebind_refuses_a_context_that_already_has_a_loadout() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("warm"), None, PrincipalId::new());

        let result = d
            .dispatch(&[s("context"), s("rebind")], &caller_with_context(ctx))
            .await;
        assert!(!result.is_ok(), "a bound context has nothing to repair");
        assert!(
            result.message().contains("already has a loadout"),
            "refusal should say why: {}",
            result.message()
        );
    }

    /// Archived contexts are retained work, inert by design — not a repair
    /// target. (`archived_at` is authoritative for archived-ness.)
    #[tokio::test]
    async fn rebind_refuses_an_archived_context() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("archived"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .delete_context_binding(ctx)
            .expect("delete the binding row");
        d.kernel_db()
            .lock()
            .archive_context(ctx)
            .expect("archive the context");

        let result = d
            .dispatch(&[s("context"), s("rebind")], &caller_with_context(ctx))
            .await;
        assert!(!result.is_ok(), "an archived context must not be rebound");
        assert!(
            result.message().contains("archived"),
            "refusal should name archival as the reason: {}",
            result.message()
        );
    }

    /// Creation stays truthful: when the rc lifecycle leaves the new context
    /// with no loadout, the success line says so instead of reporting a clean
    /// birth the operator only discovers is broken at their first real verb.
    #[tokio::test]
    async fn create_reports_a_context_its_rc_left_unbound() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("unbound-parent"), None, principal);
        let caller = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &caller);
        // No rc scripts are installed here, so nothing binds the new context.
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("fresh")], &caller)
            .await;
        assert!(result.is_ok(), "create still succeeds: {}", result.message());
        let msg = result.message();
        assert!(
            msg.contains("created context 'fresh'"),
            "the creation itself is still reported: {msg}"
        );
        assert!(
            msg.contains("no loadout") && msg.contains("kj context rebind"),
            "an unbound outcome must be reported with its repair: {msg}"
        );
    }
}
