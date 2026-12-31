//! Context subcommands: list, info, switch, create, set, log, archive, retag.

use clap::{Args, Parser, Subcommand};
use kaijutsu_types::{BlockId, ContextId, ContextState, PrincipalId};

use crate::kernel_db::{ContextRow, ContextShellRow, DemoteOutcome, GovernedAct, PromoteOutcome, KernelDb, KernelDbError, KernelDbResult};

use super::format::{
    ContextBound, format_context_table, format_context_tree, format_fork_lineage,
};
use super::refs::{parse_context_ref, resolve_context_ref};
use super::context_status::parse_status_timeout;
use super::person::Before;
use super::{boxed, KjCaller, KjDispatcher, KjResult};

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
    #[arg(skip)]
    execution: Option<crate::execution::Binding>,
    #[arg(skip)]
    project: Option<String>,
    /// Working directory for the context's shell: an existing absolute
    /// directory. `create` defaults to the current context's cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Set an env var as KEY=VALUE. Repeat the flag for more than one
    #[arg(long)]
    env: Vec<String>,
    /// Bind a guardian character directly to this context. Takes effect
    /// immediately on live contexts and overrides performer/supervisor defaults.
    #[arg(long, value_name = "CHARACTER")]
    guardian: Option<String>,
}

impl ContextConfigArgs {
    /// Config that sets only the working directory.
    pub(crate) fn with_cwd(cwd: Option<String>) -> Self {
        Self { cwd, ..Self::default() }
    }

    /// Whether nothing but the working directory is set.
    fn sets_only_cwd(&self) -> bool {
        self.env.is_empty() && self.guardian.is_none()
    }
}

impl From<ContextConfigArgs> for ContextConfig {
    fn from(a: ContextConfigArgs) -> Self {
        ContextConfig {
            cwd_spec: a.cwd,
            env_spec: a.env,
            egress: None,
            guardian_spec: a.guardian.map(Some),
            configure_guard: None,
        }
    }
}

#[derive(Subcommand, Debug)]
enum ContextCommand {
    /// Create a context performed by a character: `kj context create actor`.
    /// Uses `--name` or `<name>` (`-2`, `-3`, ... if taken), runs the
    /// character's rc directory, and copies its `model`. Requires a live character
    /// caller and operator; without operator, a caller creates only spawnable
    /// workers (an rc directory whose `rc.toml` declares `[supervise]
    /// spawnable = true`, with `actor` spawnable by default).
    #[command(alias = "new")]
    Create {
        /// The live character that performs the new context. Its supervisor's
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
        supervisor: Option<String>,
        /// Select a connected provider by fingerprint or unique label. Requires
        /// operator. With this flag, --workspace names an export, not a project
        #[arg(long, requires = "workspace", conflicts_with = "cwd", value_name = "PROVIDER")]
        execution: Option<String>,
        /// Place a direct worker in a permitted project. With --execution,
        /// start at the export root without joining a project
        #[arg(long, conflicts_with = "cwd", value_name = "LABEL")]
        workspace: Option<String>,
        /// With --cwd: if the kernel cannot use that directory when the
        /// create runs, create as if --cwd were not given and say why. A
        /// create held for approval checks when it runs
        #[arg(long = "cwd-optional", requires = "cwd")]
        cwd_optional: bool,
        /// Mark the new context isolated: opaque "context not found" to
        /// non-owners, and `kj drift` refuses inbound and outbound transfers
        /// unless invoked directly by the owner's verified user key. Labels
        /// starting with `isolated-` are automatically isolated.
        #[arg(long)]
        isolated: bool,
        #[command(flatten)]
        config: Box<ContextConfigArgs>,
    },
    /// List active contexts, the fork DAG with --tree, or with --supervisor the
    /// live contexts that answer to one context.
    #[command(alias = "ls")]
    List {
        /// Render the fork DAG as a tree
        #[arg(long, short = 't')]
        tree: bool,
        /// Include `private-*` contexts. Requires the person's verified user key
        #[arg(long, short = 'a')]
        all: bool,
        /// List the live contexts that answer to this context, including when
        /// it is archived (the way to find contexts stranded under an
        /// archived supervisor). `.` names the current context; ids and labels
        /// come from `kj context list`
        #[arg(long, value_name = "CONTEXT", conflicts_with = "tree")]
        supervisor: Option<String>,
    },
    /// Show a context's metadata (default: current; alias: `show`).
    /// Includes identity, slots, turn/gate state, actors, lineage, loadout, rc
    /// run/track, environment, and token usage.
    #[command(visible_alias = "show")]
    Info {
        /// Context to show. Defaults to the current context. Accepts `.`,
        /// `.supervisor`, a label, or an id as `kj context list` prints it.
        context: Option<String>,
    },
    /// Compact status for one or more contexts: placement, turn state, holds,
    /// pending and answerable asks, context fill, and latest shell receipt.
    /// Defaults to the current context when no targets or `--supervisor` are given.
    Status {
        /// Contexts to inspect: `.`, `.supervisor`, `<label>`, or `<hex prefix>`.
        contexts: Vec<String>,
        /// Inspect every live context answering to this supervisor.
        #[arg(long, value_name = "CONTEXT")]
        supervisor: Option<String>,
        /// Emit only rows changed since the caller's stored baseline (or a full
        /// `[baseline]` snapshot when none exists).
        #[arg(long)]
        delta: bool,
        /// Compare against this opaque cursor token instead of the caller's
        /// stored baseline (pins an explicit baseline for scripts/retries).
        /// Tokens come from `--json`; they are bound to this caller and scope.
        #[arg(long, value_name = "CURSOR")]
        since: Option<String>,
        /// Wait for a qualifying change, bounded by `--timeout`. Emits the
        /// baseline instead of waiting when none exists yet.
        #[arg(long)]
        wait: bool,
        /// Stop waiting after this many seconds (`120`, `90s`, `20m`, `2h`, `7d`; at most 7d).
        #[arg(long, default_value_t = 120, value_parser = parse_status_timeout)]
        timeout: u64,
        /// Least important change that counts: `attention` (default), `op`,
        /// `fill`/`fill:N` (percent threshold, default 10), or `any`.
        #[arg(long, value_name = "CLASS")]
        min_change: Option<String>,
        /// Print JSON instead of text. With `--delta`/`--since`/`--wait` it
        /// is an object: {"cursor": string, "baseline": bool,
        /// "unchanged": bool, "changed": [{"key", "short_id", "label",
        /// "changes": [string]}], "rows": [row objects]}. On an unchanged
        /// result `rows` reflects current state while `cursor` stays at the
        /// older baseline. `cursor` is an opaque token for a later `--since`,
        /// bound to this caller context, effective subject, and normalized
        /// target scope.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a reply wake. For its performer or verified lineage owner.
    WakeStatus {
        /// Full wake ID from `kj yield --wake-on '@replies'`.
        id: String,
    },
    /// Cancel an armed reply wake. Does not interrupt admitted turns or jobs.
    WakeCancel {
        /// Full wake ID from `kj yield --wake-on '@replies'`.
        id: String,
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
    Switch {
        /// Context to switch to. Ids and labels come from `kj context list`.
        context: String,
    },
    /// Get-or-create the well-known "scratch" context.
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
    /// move it under another supervisor with --supervisor.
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
        /// Move this context under another supervisor: the context it answers to
        /// from now on. The character of its supervisor, or its lineage root, may
        /// move it; the caller must also be the new supervisor's character or its
        /// lineage root. Refuses while the context or a context below it has
        /// pending asks, a move that would close a cycle, a root console, a
        /// judge shadow, an archived supervisor, and a supervisor whose character is
        /// retired. Needs the operator capability. One act per call: it
        /// conflicts with every other `set` option
        #[arg(
            long,
            value_name = "CONTEXT",
            conflicts_with_all = ["egress_allow", "egress_deny", "cwd", "env", "guardian", "no_guardian"]
        )]
        supervisor: Option<String>,
        /// Clear this context's explicit guardian character (falls back to
        /// performer or supervisor default).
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
    /// predecessor's supervisor, and copies the workspace,
    /// env, and cwd, then runs the `create` rc lifecycle. `ROTATED_FROM`
    /// names the predecessor by id. When the successor has a loadout, it takes
    /// the label and the ring seat, and the predecessor is archived after its
    /// `archive` rc lifecycle runs, with its judge shadows. A rotation asked
    /// for from the context's own running turn finishes when that turn ends:
    /// the turn gets one more call offering only `done`, then the archive
    /// lifecycle runs and the same commit lands. The predecessor's live actors
    /// then answer to the successor, and its archived actors keep the
    /// predecessor as their supervisor. The supervisor's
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
        /// Migrate and drop bulk: `media` (image, audio, video; alias `images`),
        /// `thinking`, `tool_results`, or `mcp:<server>`, comma-separated or
        /// repeated. Bare --migrate defaults to `media,tool_results,thinking`;
        /// `none` keeps all conversation bulk.
        #[arg(long, value_delimiter = ',')]
        drop: Vec<String>,
        /// Estimate carried history and savings without rotating or calling a model.
        #[arg(long, visible_alias = "estimate")]
        dry_run: bool,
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
        /// Start one autonomous turn on the successor as soon as the rotation
        /// commits (immediately, or when the rotating turn ends). Requires the
        /// `drive` capability and refuses consoles, handoff logs, and
        /// client-placed contexts.
        #[arg(long = "continue")]
        continue_work: bool,
    },
    /// Archive a context, retaining its history. Requires --confirm. From
    /// the live supervisor context you play, you may archive a direct actor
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
    Conclude {
        /// Context to conclude. Does not recurse into children. Ids and
        /// labels come from `kj context list`.
        context: String,
    },
    /// Pin a context to a roster digit. Keep its pin or take the lowest free digit.
    Promote {
        /// Context id or label from `kj context list`. Use the full id to
        /// restore an archived context. Restore its supervisor first or set
        /// a live one with `kj context set '<ctx>' --supervisor '<ctx>'`.
        context: String,
        /// Pin or move to this digit. An existing pin there returns to
        /// automatic placement if you may demote it. Without this option a
        /// full roster refuses new pins.
        #[arg(long, value_name = "0-9", value_parser = clap::value_parser!(u8).range(0..=9))]
        slot: Option<u8>,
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
/// working directory, env vars, egress and the guardian. `create` reuses the
/// same surface so a context can be born fully configured (fork-parity)
/// instead of needing a follow-up `kj context set`.
#[derive(Default)]
struct ContextConfig {
    cwd_spec: Option<String>,
    env_spec: Vec<String>,
    egress: Option<EgressAssignment>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(name))` = bind to character `name`.
    guardian_spec: Option<Option<String>>,
    /// Re-verified under the DB lock inside `apply_context_config` for
    /// non-privileged `kj context set` mutations (`--cwd`, `--env`, `--guardian`).
    configure_guard: Option<ConfigureGuard>,
}

struct ConfigureGuard {
    actor_id: kaijutsu_types::PrincipalId,
    principal_id: kaijutsu_types::PrincipalId,
    acts_as_owner: bool,
    holds_other_key: bool,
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

/// How a new context row gets its performer, supervisor and slots.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CharacterPlacement {
    /// The context has no performer (a handoff log, scratch) and answers to
    /// `supervisor`.
    Supervisor(ContextId),
    /// The context is new, performed by `performer`, under
    /// `supervisor`, with the character's model and slots copied fresh (a
    /// created context, or a judge shadow under its seat).
    Start { performer: kaijutsu_types::PrincipalId, supervisor: Option<ContextId> },
    /// The context is a shadow performed by `performer` under `supervisor`, with
    /// the slots copied fresh and its `model` slot taken from the
    /// character's slot of `model_role`.
    Shadow { performer: kaijutsu_types::PrincipalId, supervisor: ContextId, model_role: &'static str },
    /// The context is the successor of `predecessor`: its character, with
    /// the character's model and slots copied fresh and the predecessor's supervisor.
    /// A client-driven predecessor refuses.
    Rotate { predecessor: ContextId },
    /// The context mirrors an external agent session that drives it, performed
    /// by `performer` under `supervisor`: the character's slots are copied except
    /// `model` and `distill`, and its placement is `client` for its life.
    Session { performer: kaijutsu_types::PrincipalId, supervisor: ContextId },
}

/// What `kj session attach` hands `context_create` for a client-driven
/// session: the binding to write with the context, and the rc directory
/// whose `rc.toml` declared the placement.
pub(crate) struct ClientSession {
    pub binding: crate::kernel_db::AgentSessionRow,
    /// The performer attach resolved, and its rc directory then.
    pub performer: kaijutsu_types::PrincipalId,
    pub rc_dir: String,
}

/// The refusal for rotating a client-driven context, which would re-copy the
/// character's current model into a successor.
pub(crate) fn client_rotation_refusal(name: &str) -> String {
    format!(
        "{name} is driven by an external client, and rotating it would start a context the kernel runs; \
         nothing changed. End the client session, then attach again for a fresh context"
    )
}

/// Insert a new context only while its model approval assignment is valid.
/// The check follows insertion within one database transaction so a retirement
/// or a supervisor move cannot leave a visible self-reviewed model context.
#[cfg(test)]
fn insert_new_context_checked(db: &KernelDb, row: &ContextRow, placement: CharacterPlacement) -> KernelDbResult<()> {
    db.in_transaction(|db| {
        insert_new_context_rows(db, row, placement)?;
        if matches!(placement, CharacterPlacement::Start { .. }) {
            db.start_actor_instance(row.context_id)?;
        }
        Ok(())
    })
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
        CharacterPlacement::Start { performer, supervisor } => {
            live_character(performer)?;
            if supervisor.is_none() {
                return Err(KernelDbError::Validation(
                    "a new context answers to a supervisor: only a root console has none, and `kj character create` makes it".into(),
                ));
            }
            Some(performer)
        }
        CharacterPlacement::Shadow { performer, .. } => {
            live_character(performer)?;
            Some(performer)
        }
        CharacterPlacement::Rotate { predecessor } => {
            if db.context_placement(predecessor)? == crate::kernel_db::ContextPlacement::Client {
                return Err(KernelDbError::Validation(client_rotation_refusal(&db.context_name(predecessor))));
            }
            let performer = db.require_context_character(predecessor)?.principal_id;
            live_character(performer)?;
            Some(performer)
        }
        CharacterPlacement::Session { performer, .. } => {
            live_character(performer)?;
            Some(performer)
        }
        CharacterPlacement::Supervisor(_) => None,
    };
    // A converted performer's grants come from its authority file, resolved
    // before anything is written so an unplaceable character creates nothing.
    let initial_grants = match performer {
        Some(performer) => {
            let kind = match placement {
                CharacterPlacement::Session { .. } => crate::kernel_db::ContextPlacement::Client,
                _ => crate::kernel_db::ContextPlacement::Kernel,
            };
            db.placement_authority_for(performer, kind)?
        }
        None => None,
    };
    db.insert_context_with_document(row, default_ws)?;
    match placement {
        CharacterPlacement::Supervisor(supervisor) => {
            db.check_supervisor_edge(row.context_id, None, Some(supervisor))?;
            db.set_context_supervisor(row.context_id, Some(supervisor))?;
        }
        CharacterPlacement::Start { performer, supervisor } => {
            db.write_context_character(row.context_id, performer, supervisor, None)?;
        }
        CharacterPlacement::Shadow { performer, supervisor, model_role } => {
            db.write_context_character_modeled(row.context_id, performer, Some(supervisor), None, Some(model_role))?;
        }
        CharacterPlacement::Session { performer, supervisor } => {
            db.write_context_character_client(row.context_id, performer, Some(supervisor))?;
        }
        CharacterPlacement::Rotate { predecessor } => {
            // The successor rides the predecessor's beat tracks, as a fork does.
            db.copy_attachments(predecessor, row.context_id)?;
            // Watches restart on the successor; the predecessor's stay with it.
            db.copy_watches(predecessor, row.context_id)?;
            let predecessor = db.require_context_character(predecessor)?;
            // Only a root console rotates into a context with no supervisor.
            db.check_supervisor_edge(row.context_id, Some(predecessor.principal_id), predecessor.supervisor_ctx)?;
            db.write_context_character(row.context_id, predecessor.principal_id, predecessor.supervisor_ctx, predecessor.persona.as_deref())?;
        }
    }
    if let Some(table) = initial_grants {
        // A successor never launders a restriction its predecessor carried,
        // and keeps the optional entries a person switched on for it.
        if let CharacterPlacement::Rotate { predecessor } = placement {
            db.copy_binding_revocations(predecessor, row.context_id)?;
            db.copy_binding_activations(predecessor, row.context_id)?;
        }
        let grants = db.context_ceiling(row.context_id, &table)?;
        let grants = db.grants_minus_revocations(row.context_id, grants)?;
        db.write_initial_binding(row.context_id, &grants)?;
        db.write_binding_basis(row.context_id, &table.grants)?;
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
        self.kernel_db().lock().require_local_execution(context).map_err(|e| e.to_string())?;
        let identity = crate::runtime::context_shell::ShellIdentity {
            requester: caller.inv.principal_id, performer: caller.inv.actor_id, reviewer: caller.inv.reviewer_id,
            context, session: caller.inv.session_id,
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
        self.kernel_db().lock().in_transaction(|db| Self::write_context_config(db, target_id, cfg))
            .map_err(|e| e.to_string())
    }

    fn write_context_config(db: &KernelDb, target_id: ContextId, cfg: &ContextConfig) -> KernelDbResult<Vec<String>> {
                if let Some(guard) = &cfg.configure_guard {
                    let row = db.get_context(target_id)?.ok_or_else(|| {
                        crate::kernel_db::KernelDbError::NotFound(format!(
                            "context {}",
                            target_id.short()
                        ))
                    })?;
                    let performs = row.performer == Some(guard.actor_id);
                    let owns = guard.acts_as_owner
                        && db.live_lineage_root(target_id)? == Some(guard.principal_id);
                    let governs = match db.context_authority(
                        target_id,
                        guard.actor_id,
                        crate::kernel_db::GovernedAct::Move,
                    )? {
                        Ok(crate::kernel_db::Authority::LineageRoot) => !guard.holds_other_key,
                        Ok(_) => true,
                        Err(_) => false,
                    };
                    if !performs && !owns && !governs {
                        return Err(crate::kernel_db::KernelDbError::Validation(format!(
                            "context {} is outside this caller's governed lineage",
                            target_id.short()
                        )));
                    }
                }
                let mut changes = Vec::new();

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
    }

    pub(crate) async fn dispatch_context(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<ContextArgs>("context", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        if let Err(refused) = self.require_context_mutation(&parsed.command, caller) {
            return refused;
        }

        match parsed.command {
            ContextCommand::List { tree, all, supervisor } => {
                boxed(|| self.context_list(tree, all, supervisor.as_deref(), caller)).await
            }
            ContextCommand::Info { context } => {
                boxed(|| self.context_info(context.as_deref(), caller)).await
            }
            ContextCommand::Status { contexts, supervisor, delta, since, wait, timeout, min_change, json } => {
                boxed(|| self.context_status(
                    &contexts,
                    supervisor.as_deref(),
                    delta,
                    since.as_deref(),
                    wait,
                    timeout,
                    min_change.as_deref(),
                    json,
                    caller,
                )).await
            }
            ContextCommand::WakeStatus { id } => self.reply_wake_receipt(&id, false, caller),
            ContextCommand::WakeCancel { id } => self.reply_wake_receipt(&id, true, caller),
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
            ContextCommand::Set { context, supervisor: Some(supervisor), .. } => {
                boxed(|| self.context_set_supervisor(context.as_deref(), &supervisor, caller)).await
            }
            ContextCommand::Set { context, egress_allow, egress_deny, supervisor: None, no_guardian, config } => {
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
            ContextCommand::Create { character, name, parent, supervisor, execution, workspace, cwd_optional, isolated, mut config } => {
                if execution.is_none() {
                    config.project = workspace;
                } else if let (Some(provider), Some(workspace)) = (execution, workspace) {
                    if let Err(e) = self.require_cap(caller, crate::mcp::Capability::Operator, "context create --execution") {
                        return e;
                    }
                    config.execution = match self.kernel().execution().resolve(&provider, &workspace) {
                        Ok(binding) => Some(binding),
                        Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                    };
                }
                boxed(|| self.context_create_inner(
                    name.as_deref(),
                    parent.as_deref(),
                    supervisor.as_deref(),
                    &character,
                    cwd_optional,
                    isolated,
                    *config,
                    None,
                    caller,
                    None,
                    None,
                ))
                .await
            }
            ContextCommand::Rotate { context, migrate, drop, dry_run, compact, keep, handoff, continue_work } => {
                let compact = compact.then(|| keep.map_or(DEFAULT_ROTATE_KEEP, |keep| keep as usize));
                // Boxed, as create and archive are: the rotation carries the
                // successor's create lifecycle and its own archive lifecycle,
                // and every `kj context` dispatch future would hold them.
                boxed(|| self.context_rotate(
                    context.as_deref(),
                    (migrate || !drop.is_empty()).then_some(drop.as_slice()),
                    compact,
                    handoff.as_deref(),
                    continue_work,
                    dry_run,
                    caller,
                ))
                .await
            }
            ContextCommand::Conclude { context } => boxed(|| self.context_conclude(&context, caller)).await,
            ContextCommand::Promote { context, slot } => boxed(|| self.context_promote(&context, slot, caller)).await,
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

    /// A seat without `operator` creates only spawnable workers.
    async fn require_spawnable(&self, character: &str, rc_dir: &str) -> Result<(), KjResult> {
        match crate::rc::rc_toml::supervise_spawnable(self, rc_dir).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(KjResult::Err(format!(
                "kj context create: a seat without `operator` creates only spawnable workers \
                 (an rc directory whose rc.toml declares `[supervise] spawnable = true`, or \
                 `actor` by default); '{character}' runs `{rc_dir}`, which is not spawnable"
            ))),
            Err(e) => Err(KjResult::Err(format!("kj context create: {e}"))),
        }
    }

    /// What `kj context create` or `set` refuses `caller` before it changes
    /// anything, or whether it needs a person, for [`Self::hold_for_person`].
    pub(super) async fn context_refusal(&self, argv: &[String], caller: &KjCaller) -> Result<Before, KjResult> {
        let Ok(parsed) = super::try_parse_cached::<ContextArgs, _, _>(&argv[1..]) else { return Ok(Before::Run) };
        self.require_context_mutation(&parsed.command, caller)?;
        match parsed.command {
            ContextCommand::Set { context, supervisor: Some(supervisor), .. } => {
                if !self.move_changes_judge_or_person(context.as_deref(), &supervisor, caller)? {
                    return Ok(Before::Run);
                }
            }
            ContextCommand::Set { context, egress_allow, .. } if !egress_allow.is_empty() => {
                let target = {
                    let db = self.kernel_db().lock();
                    super::refs::resolve_context_arg(context.as_deref(), caller, &db)
                        .map_err(|e| KjResult::Err(format!("kj context set: {e}")))?
                };
                self.require_authority(target, caller, GovernedAct::Egress)
                    .map_err(|refusal| KjResult::Err(format!("kj context set: {refusal}")))?;
            }
            ContextCommand::Create { character, .. }
                if self.require_cap(caller, crate::mcp::Capability::Operator, "context").is_err() =>
            {
                let sheet = self.kernel_db().lock().get_character_by_name(&character)
                    .map_err(|e| KjResult::Err(format!("kj context create: {e}")))?;
                if let Some(rc_dir) = sheet.and_then(|sheet| crate::rc::performer_rc_dir(&sheet).ok()) {
                    self.require_spawnable(&character, &rc_dir).await?;
                }
            }
            _ => {}
        }
        Ok(Before::Ask)
    }

    /// Whether `kj context set --supervisor` would change which guardian is
    /// bound over the moved context or one below it, or which person is at the
    /// top of its chain. The move is made and rolled back to see. The inner
    /// `Err` is the refusal the move itself would give.
    fn move_changes_judge_or_person(&self, context: Option<&str>, supervisor: &str, caller: &KjCaller) -> Result<bool, KjResult> {
        let refused = |e: String| KjResult::Err(format!("kj context set --supervisor: {e}"));
        let db = self.kernel_db().lock();
        let (target, _) = resolve_character_arg(context, caller, &db).map_err(refused)?;
        let supervisor = resolve_supervisor_arg(supervisor, caller, &db, false).map_err(refused)?;
        let mut seen = None;
        let rolled_back: KernelDbResult<()> = db.in_transaction(|db| {
            // The moved context and every live one whose chain runs through it.
            let mut moved = vec![target];
            for row in db.list_active_contexts()? {
                let mut above = row.supervisor_ctx;
                let mut visited = std::collections::HashSet::from([row.context_id]);
                while let Some(id) = above.filter(|id| visited.insert(*id)) {
                    if id == target {
                        moved.push(row.context_id);
                        break;
                    }
                    above = db.get_context(id)?.and_then(|row| row.supervisor_ctx);
                }
            }
            let standing = |db: &KernelDb| -> KernelDbResult<Vec<_>> {
                moved.iter().map(|id| Ok((judge_of(db, *id)?, db.live_lineage_root(*id)?))).collect()
            };
            let before = standing(db)?;
            seen = Some(match set_supervisor(db, target, supervisor, caller) {
                Ok(_) => Ok(standing(db)? != before),
                Err(refusal) => Err(refusal),
            });
            Err(KernelDbError::Validation("a move tried and rolled back".into()))
        });
        match (seen, rolled_back) {
            (Some(outcome), _) => outcome.map_err(refused),
            (None, Err(e)) => Err(refused(e.to_string())),
            (None, Ok(())) => Err(refused("the move could not be tried".into())),
        }
    }

    /// The capability `command` needs before it runs.
    fn require_context_mutation(&self, command: &ContextCommand, caller: &KjCaller) -> Result<(), KjResult> {
        // Mutating an existing context requires Operator. `scratch` (bootstrap
        // entry point), read/navigation verbs, and `rebind` (re-runs rc lifecycle
        // to assign loadouts; gating it behind Operator would lock out the repair
        // it exists to provide) stay ungated. `conclude`/`promote`/`demote`
        // check per-target authority in `require_placement_authority`; bulk
        // `archive`/`rotate` take Operator or a live root character; single
        // `archive` checks the direct-supervisor exception after target resolution.
        let changes_controls = matches!(command, ContextCommand::Control(c) if c.changes_list());
        if (changes_controls || matches!(
            command,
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
            let house_set = matches!(
                command,
                ContextCommand::Set { egress_allow, egress_deny, supervisor, no_guardian, config, .. }
                    if egress_allow.is_empty()
                        && egress_deny.is_empty()
                        && supervisor.is_none()
                        && !*no_guardian
                        && config.guardian.is_none()
            ) && self.require_cap(caller, crate::mcp::Capability::House, "context").is_ok();
            let supervisor_seat = self.require_cap(caller, crate::mcp::Capability::Supervise, "context").is_ok();
            let supervisor_set = if let ContextCommand::Set { context, .. } = command
                && supervisor_seat
            {
                let db = self.kernel_db().lock();
                match super::refs::resolve_context_arg(context.as_deref(), caller, &db) {
                    Ok(target) => match db.context_authority(
                        target,
                        caller.inv.actor_id,
                        crate::kernel_db::GovernedAct::Move,
                    ) {
                        Ok(Ok(_)) => true,
                        Ok(Err(_)) => false,
                        Err(e) => return Err(KjResult::Err(format!("kj context set: {e}"))),
                    },
                    Err(_) => false,
                }
            } else {
                false
            };
            let supervisor_allowed = (matches!(
                command,
                ContextCommand::Create { .. } | ContextCommand::Rotate { .. }
            ) && supervisor_seat)
                || supervisor_set;
            let human = matches!(command, ContextCommand::Archive { .. } | ContextCommand::Rotate { .. })
                && match self.caller_is_live_root(caller) {
                    Ok(human) => human,
                    Err(e) => return Err(KjResult::Err(format!("kj context: {e}"))),
                };
            // An enrolled agent key may create a context performed by its own
            // character from the person's root console; `context_create` then
            // holds the create to that key's own seat.
            let own_seat = matches!(&command, ContextCommand::Create { character, .. }
                if self.enrolled_bootstrap(caller).is_some_and(|bootstrap| bootstrap.agent_name == *character));
            if !house_set && !supervisor_allowed && !human && !own_seat {
                return Err(denied);
            }
        }
        Ok(())
    }

    async fn context_list(&self, tree: bool, all: bool, supervisor: Option<&str>, caller: &KjCaller) -> KjResult {
        let is_user_key = self.kernel().session_holds_user_key(caller.inv.session_id);
        if all && !is_user_key {
            return KjResult::Err(
                "kj context list --all: requires the person's verified user key; agents cannot list private contexts"
                    .to_string(),
            );
        }
        let owner_user_key = is_user_key.then_some(caller.inv.principal_id);
        let db = self.kernel_db().lock();
        let visible = |row: &ContextRow| -> Result<bool, String> {
            if let Some(owner) = db
                .isolated_context_owner(row.context_id)
                .map_err(|e| e.to_string())?
                && owner_user_key != Some(owner)
            {
                return Ok(false);
            }
            if !all
                && let Some(label) = row.label.as_deref()
                && self.kernel().is_private_label(label)
            {
                return Ok(false);
            }
            Ok(true)
        };
        if let Some(supervisor) = supervisor {
            let listed = (|| -> Result<Vec<ContextRow>, String> {
                let supervisor = resolve_supervisor_arg(supervisor, caller, &db, true)?;
                let raw = db.list_actors(supervisor).map_err(|e| e.to_string())?;
                let mut filtered = Vec::with_capacity(raw.len());
                for row in raw {
                    if visible(&row)? {
                        filtered.push(row);
                    }
                }
                Ok(filtered)
            })();
            match listed {
                Ok(contexts) => {
                    let bound = context_bindings(&db, contexts.iter());
                    let text = format_context_table(&contexts, caller.inv.context_id, &bound);
                    let ids = context_handles(contexts.iter());
                    KjResult::ok_with_data(text, ids)
                }
                Err(e) => KjResult::Err(format!("kj context list: {e}")),
            }
        } else if tree {
            let listed = (|| -> Result<Vec<(ContextRow, i64)>, String> {
                let raw = db.context_dag().map_err(|e| e.to_string())?;
                let mut filtered = Vec::with_capacity(raw.len());
                for (row, depth) in raw {
                    if visible(&row)? {
                        filtered.push((row, depth));
                    }
                }
                Ok(filtered)
            })();
            match listed {
                Ok(dag) => {
                    let bound = context_bindings(&db, dag.iter().map(|(row, _)| row));
                    let text = format_context_tree(&dag, caller.inv.context_id, &bound);
                    let ids = context_handles(dag.iter().map(|(row, _)| row));
                    KjResult::ok_with_data(text, ids)
                }
                Err(e) => KjResult::Err(format!("kj context list: {e}")),
            }
        } else {
            let listed = (|| -> Result<Vec<ContextRow>, String> {
                let raw = db.list_active_contexts().map_err(|e| e.to_string())?;
                let mut filtered = Vec::with_capacity(raw.len());
                for row in raw {
                    if visible(&row)? {
                        filtered.push(row);
                    }
                }
                Ok(filtered)
            })();
            match listed {
                Ok(contexts) => {
                    let bound = context_bindings(&db, contexts.iter());
                    let text = format_context_table(&contexts, caller.inv.context_id, &bound);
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
        let (cost, side_costs) = match self.context_cost(row.context_id).await {
            Ok(costs) => costs,
            Err(e) => return KjResult::Err(format!("kj context info: {e}")),
        };
        // A context with no performer still routes its asks: the gate climbs
        // the supervisor chain with the system as the actor.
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
            side_costs: &side_costs,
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
        // The supervisor this context answers to, the same fact the turn path
        // reads (llm_stream.rs).
        let supervisor = match crate::llm::system_prompt::supervisor_fact(&self.kernel_db().lock(), target_id) {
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

        let loadable_tools = match self.kernel().loadable_tools(target_id).await {
            Ok(found) => found,
            Err(e) => return KjResult::Err(format!("kj context prompt: binding: {e}")),
        };
        let project = match crate::llm::system_prompt::project_fact(
            &self.kernel_db().lock(), self.kernel().execution(), target_id, caller.inv.context_id, caller.inv.actor_id,
        ) {
            Ok(fact) => fact,
            Err(error) => return KjResult::Err(format!("kj context prompt: project: {error}")),
        };
        let situational = crate::llm::SituationalContext {
            project,
            context_id: Some(target_id),
            context_label: ctx_label.clone(),
            context_state: ctx_state,
            provider: resolved_backend.clone(),
            model: resolved_model.clone(),
            performer,
            supervisor,
            loadable_tools,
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
        let Some(ctx_id) = caller.inv.context_id else {
            return KjResult::ok("No active context joined. Use `kj context switch` to join one.");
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
                if Some(target_id) == caller.inv.context_id {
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
    /// answering to the caller's context (or `--supervisor` if authorized).
    /// `--parent` is provenance only and defaults to the caller's context.
    ///
    /// With `client_session`, the context is client-driven
    /// ([`CharacterPlacement::Session`]) and the session's binding is written
    /// for it in the transaction that inserts it, before any rc script runs;
    /// the create scripts see `KJ_PLACEMENT=session`. The transaction refuses
    /// when the performer's rc directory is no longer the one whose `rc.toml`
    /// declared the placement.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn context_create(
        &self,
        label: Option<&str>,
        parent: Option<&str>,
        supervisor: Option<&str>,
        character: &str,
        cwd_optional: bool,
        config: ContextConfigArgs,
        client_session: Option<&ClientSession>,
        caller: &KjCaller,
    ) -> KjResult {
        self.context_create_inner(label, parent, supervisor, character, cwd_optional, false, config, client_session, caller, None, None).await
    }

    /// [`Self::context_create`] recording the exact `ContextId` committed to
    /// SQLite (so `kj session attach` never recovers an unrelated context by
    /// label after a post-commit lifecycle failure).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn context_create_for_session(
        &self,
        label: Option<&str>,
        parent: Option<&str>,
        supervisor: Option<&str>,
        character: &str,
        cwd_optional: bool,
        config: ContextConfigArgs,
        client_session: Option<&ClientSession>,
        caller: &KjCaller,
        committed_id: &mut Option<ContextId>,
    ) -> KjResult {
        self.context_create_inner(label, parent, supervisor, character, cwd_optional, false, config, client_session, caller, None, Some(committed_id)).await
    }

    /// [`Self::context_create`] for a template someone reviewed. With
    /// `expect`, the create refuses before any write when the character no
    /// longer resolves to the reviewed performer and rc directory, and the rc
    /// create lifecycle runs no script unless the scripts it loads are the
    /// reviewed ones (`rc::ExpectedCreate`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn context_create_expecting(
        &self,
        label: Option<&str>,
        parent: Option<&str>,
        supervisor: Option<&str>,
        character: &str,
        cwd_optional: bool,
        config: ContextConfigArgs,
        client_session: Option<&ClientSession>,
        caller: &KjCaller,
        expect: Option<&crate::rc::ExpectedCreate>,
    ) -> KjResult {
        self.context_create_inner(label, parent, supervisor, character, cwd_optional, false, config, client_session, caller, expect, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn context_create_inner(
        &self,
        label: Option<&str>,
        parent: Option<&str>,
        supervisor: Option<&str>,
        character: &str,
        cwd_optional: bool,
        isolated: bool,
        config: ContextConfigArgs,
        client_session: Option<&ClientSession>,
        caller: &KjCaller,
        expect: Option<&crate::rc::ExpectedCreate>,
        committed_id: Option<&mut Option<ContextId>>,
    ) -> KjResult {
        let execution = config.execution.clone();
        let project_label = config.project.clone();
        let cwd_only = execution.is_none() && project_label.is_none() && config.sets_only_cwd();
        let mut cfg: ContextConfig = config.into();
        let label_named = label.is_some();

        // A new context answers to its creator's context, so only a live
        // character may create one.
        match self.kernel_db().lock().get_character(caller.inv.actor_id) {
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
                    "kj context create: no character named '{character}'; use `kj character list` or `kj character create '<name>'`"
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
            if let Some(expected) = expect
                && (sheet.principal_id != expected.performer || rc_dir != expected.rc_dir)
            {
                return KjResult::Err(format!(
                    "kj context create: {}: '{character}' is no longer the reviewed character or rc directory; nothing was created",
                    crate::rc::STALE_TEMPLATE
                ));
            }
            (sheet.principal_id, label, rc_dir)
        };
        // Without operator, supervisors create only spawnable workers (actor,
        // coder, or any rc directory whose rc.toml declares [supervise]
        // spawnable = true). Live root characters and the rc lifecycle retain
        // full scope.
        // An enrolled agent key that lacks it makes only its own seat, whatever
        // character it runs; the shape is checked once the parent and supervisor are known.
        let mut own_seat_only = None;
        let own_client_subagent = client_session.is_some_and(|cs| {
            !cs.binding.is_top_level()
                && cs.performer == caller.inv.actor_id
                && performer == caller.inv.actor_id
        });
        if self.require_cap(caller, crate::mcp::Capability::Operator, "context").is_err() {
            match self.caller_is_live_root(caller) {
                Ok(true) => {}
                Ok(false) => {
                    own_seat_only = self.enrolled_bootstrap(caller);
                    if own_seat_only.is_none() && !own_client_subagent {
                        if let Err(refused) = self.require_spawnable(&character, &rc_dir).await {
                            return refused;
                        }
                    }
                }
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

        // The supervisor: the context `--supervisor` names, which the caller's
        // character must be the character of or the lineage root of, or else
        // the caller's own context. A caller with no context has nothing to
        // answer to, and the kernel does not guess one.
        let supervisor_ctx = {
            let db = self.kernel_db().lock();
            let (context, via_flag) = match supervisor {
                Some(supervisor) => match resolve_supervisor_arg(supervisor, caller, &db, false) {
                    Ok(id) => (id, true),
                    Err(e) => return KjResult::Err(format!("kj context create: --supervisor: {e}")),
                },
                None => match caller.inv.context_id {
                    Some(id) => (id, false),
                    None => return KjResult::Err(
                        "kj context create: the new context's supervisor is the context it is created from, \
                         and the caller has no current context; run this from the context that should \
                         supervise it, or name one with --supervisor"
                            .to_string(),
                    ),
                },
            };
            if project_label.is_some() && caller.inv.context_id != Some(context) {
                return KjResult::Err("kj context create: --supervisor must be your current context for project placement".into());
            }
            // By default, anyone may start an actor in a root's own console
            // (the gate's ask to the root is the control there), and a
            // context's own rc lifecycle may start one under itself, as it
            // may archive its own actor. Every other context, and any
            // explicit --supervisor, follows the placing rule.
            let in_rc_lifecycle = caller.privileged && caller.inv.rc_depth > 0;
            let enrolled_own_hub = own_seat_only.as_ref().is_some_and(|bootstrap| {
                matches!(
                    super::session::live_hub_of_console(&db, bootstrap.console),
                    Ok(Some(hub)) if hub == context
                )
            });
            let exempt = enrolled_own_hub
                || (!via_flag && (in_rc_lifecycle || match db.is_root_console(context) {
                    Ok(root_console) => root_console,
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                }));
            if !exempt {
                match db.may_place_under(context, caller.inv.actor_id) {
                    Ok(Ok(_)) => {}
                    Ok(Err(refusal)) => return KjResult::Err(format!("kj context create: {refusal}")),
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                }
            }
            context
        };

        if let Some(bootstrap) = &own_seat_only {
            let hub = super::session::live_hub_of_console(&self.kernel_db().lock(), bootstrap.console);
            let under_console = parent_id == Some(bootstrap.console)
                && supervisor.is_none()
                && supervisor_ctx == bootstrap.console;
            let under_hub = matches!(
                (&hub, parent_id, supervisor),
                (Ok(Some(hub)), Some(parent), Some(sup))
                    if *hub == parent && ContextId::parse(sup).ok() == Some(*hub) && *hub == supervisor_ctx
            );
            if performer != bootstrap.agent || !cwd_only || (!under_console && !under_hub) {
                return KjResult::Err(format!(
                    "kj context create: an enrolled agent key makes only its own seat: performed by {}, under the \
                     console it works from (or its MCP hub), answering to it, with no setting but --cwd",
                    bootstrap.agent_name
                ));
            }
        }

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
                     `kj character set '{character}' --rc '<dir>'`, or run `kaijutsu-server rc \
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
            && let Some(check_in) = parent_id.or(caller.inv.context_id)
            && let Err(e) = self.check_cwd(caller, check_in, &cwd).await
        {
            cwd_refused = Some(format!("--cwd {e}"));
            cfg.cwd_spec = None;
        }

        // Without `--cwd`, the new context starts in the caller's cwd, as
        // `kj fork` does. A cwd that no longer resolves refuses the create.
        if execution.is_none() && project_label.is_none() && cfg.cwd_spec.is_none()
            && let Some(current) = caller.inv.context_id
        {
            if let Err(e) = self.kernel_db().lock().require_local_execution(current) {
                return KjResult::Err(format!("kj context create: cwd inheritance {e}; specify --execution and --workspace"));
            }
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
        let Some(cwd_check_context) = parent_id.or(caller.inv.context_id) else {
            return KjResult::Err("kj context create: no parent context".into());
        };
        if let Err(e) = self.resolve_context_config(&cfg, caller, cwd_check_context).await {
            return KjResult::Err(format!("kj context create: {e}"));
        }
        let template = if project_label.is_some() && expect.is_none() {
            let scripts = match crate::rc::create_script_pin(self.kernel().vfs(), &rc_dir).await {
                Ok(scripts) if !scripts.is_empty() => scripts,
                Ok(_) => return KjResult::Err("kj context create: the create lifecycle is empty".into()),
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            };
            Some(crate::rc::ExpectedCreate { performer, rc_dir: rc_dir.clone(), scripts })
        } else {
            None
        };
        let expect = expect.or(template.as_ref());
        let mut project = match project_label.as_deref() {
            Some(name) => {
                if caller.cancel.is_cancelled() {
                    return KjResult::Err("kj context create: project placement was cancelled".into());
                }
                match super::project_create::ProjectCreate::prepare(self, name, supervisor_ctx, performer, caller).await {
                    Ok(project) => Some(project),
                    Err(e) => return KjResult::Err(format!("kj context create: {e}")),
                }
            }
            None => None,
        };
        let mut project_settings = None;
        let new_id = ContextId::new();

        // Resolve the performer before validating its model assignment. The
        // final insertion repeats the liveness and reviewer checks under its
        // transaction because either can change while that async validation runs.
        // The requester remains the context creator; rc output belongs to the
        // invoking performer.
        let admission = {
            // The context does not exist yet, so routing starts at the supervisor
            // it will name. A context a person performs runs no model turn,
            // so it has no model performer to review.
            // Resolve the authority file first, outside the insert transaction,
            // so the latch it records survives a refusal.
            {
                let kind = match client_session {
                    None => crate::kernel_db::ContextPlacement::Kernel,
                    Some(_) => crate::kernel_db::ContextPlacement::Client,
                };
                let db = self.kernel_db().lock();
                if let Err(e) = db.settle_authority(performer).and_then(|()| db.placement_authority_for(performer, kind).map(|_| ())) {
                    return KjResult::Err(format!("kj context create: {e}"));
                }
            }
            let person = match self.kernel_db().lock().is_person(performer) {
                Ok(person) => person,
                Err(error) => return KjResult::Err(format!("kj context create: {error}")),
            };
            if !person
                && let Err(error) = self.kernel().validate_model_review_assignment(crate::kernel_db::ReviewFrom::Supervisor(supervisor_ctx), performer).await
            {
                return KjResult::Err(format!("kj context create: {error}"));
            }
            let row = ContextRow {
                context_id: new_id,
                label: Some(label.clone()),
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.inv.principal_id,
                forked_from: parent_id,
                fork_kind: None,
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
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
            let should_isolate = isolated || self.kernel().is_isolated_label(&label);
            let inserted = db.in_transaction(|db| {
                match client_session {
                    None => {
                        let placement = CharacterPlacement::Start { performer, supervisor: Some(supervisor_ctx) };
                        insert_new_context_rows(db, &row, placement)?;
                        if let Some(project) = &project {
                            project.insert(db, new_id)?;
                            project_settings = Some(Self::write_context_config(db, new_id, &cfg)?);
                        } else if let Some(binding) = &execution {
                            db.insert_execution_binding(new_id, binding)?;
                        } else {
                            db.start_actor_instance(new_id)?;
                        }
                    }
                    Some(session) => {
                        let now = db.get_character(performer)?.and_then(|sheet| sheet.rc_dir);
                        if performer != session.performer || now.as_deref() != Some(session.rc_dir.as_str()) {
                            return Err(KernelDbError::Validation(format!(
                                "character '{character}' or its rc directory '{}' changed while the session attached; \
                                 nothing was created. Attach again",
                                session.rc_dir
                            )));
                        }
                        insert_new_context_rows(db, &row, CharacterPlacement::Session { performer, supervisor: supervisor_ctx })?;
                        db.upsert_agent_session(&crate::kernel_db::AgentSessionRow { context_id: new_id, ..session.binding.clone() })?;
                    }
                }
                if should_isolate {
                    let owner = match db.live_lineage_root(new_id)? {
                        Some(root) => root,
                        None => caller.inv.principal_id,
                    };
                    db.set_context_isolated(new_id, owner)?;
                }
                Ok(())
            });
            if let Err(e) = inserted {
                return KjResult::Err(format!("kj context create: {e}"));
            }
            if let Some(project) = &mut project {
                project.committed(new_id);
            }
            if let Some(slot) = committed_id {
                *slot = Some(new_id);
            }
            crate::runtime::admission::ContextAdmission::for_inserted(&row)
        };
        // Project placement wakes the supervisor only after startup settles.
        if project.is_none() {
            self.membership_changed();
        }

        // Register in DriftRouter
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(new_id, Some(&label), parent_id, caller.inv.principal_id) {
                return KjResult::Err(format!("kj context create: {e}"));
            }
        }

        let config_changes = match project_settings {
            Some(changes) => changes,
            None => match self.apply_context_config(new_id, &cfg).await {
                Ok(changes) => changes,
                Err(e) => return KjResult::Err(format!("kj context create: {e}")),
            },
        };

        // Run rc create-lifecycle scripts after committing the context. Script
        // failures retain their Error blocks. Lifecycle bookkeeping faults
        // report the committed state; retained settlement retries without
        // running source. Rebind only repairs a missing loadout.
        let lifecycle = crate::rc::run_expecting(
            self,
            crate::rc::RcInvocation {
                parent: parent_id,
                ..crate::rc::RcInvocation::new("create", &admission, &caller.cancel)
            },
            caller,
            expect,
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
        if let Some(binding) = &execution {
            msg.push_str(&format!(" [execution={} workspace={}]", binding.provider, binding.workspace));
            match self.kernel_db().lock().get_context_binding(new_id) {
                Ok(Some(b)) if b.allows_tool(&crate::mcp::InstanceId::new("builtin.shell"), "shell")
                    && b.allows(&crate::mcp::Capability::Exec) => {}
                Ok(_) => msg.push_str(" — remote execution unavailable: the child needs both shell and exec"),
                Err(e) => msg.push_str(&format!(" — could not verify the child's execution authority: {e}")),
            }
        }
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
        // A failed create script is the cause of whatever the checks below
        // find, so it is named first: its path, the run, and any authority
        // refusals, never the script's output.
        let lifecycle = super::session::create_lifecycle_report(&self.kernel_db().lock(), new_id);
        match &lifecycle {
            Ok(None) => {}
            Ok(Some(report)) => {
                let outcome = report["outcome"].as_str().unwrap_or("unknown");
                let failed: Vec<&str> = report["failed_scripts"].as_array().into_iter().flatten().filter_map(|s| s.as_str()).collect();
                msg.push_str(&format!("\nWARNING: its rc create lifecycle is {outcome}"));
                if !failed.is_empty() {
                    msg.push_str(&format!(" (failed: {})", failed.join(", ")));
                }
                if let Some(run) = report["run_id"].as_str() {
                    msg.push_str(&format!("; read it with `kj ledger runs '{run}'`"));
                }
                msg.push_str(&super::session::authority_denial_lines(report));
            }
            Err(e) => msg.push_str(&format!("\nWARNING: could not read back its rc create lifecycle: {e}")),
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
        match self.bound_with_nothing_loaded(new_id, caller.inv.principal_id).await {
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
        if let Some(project) = &mut project {
            if let Err(e) = project.activate(caller).await {
                return KjResult::Err(format!("kj context create: project worker {} did not start: {e}", new_id.short()));
            }
            if let Some(name) = &project_label {
                msg.push_str(&format!("\nProject: {name}"));
            }
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": new_id.to_hex(),
            "no_model": no_model,
            "cwd_refused": cwd_refused,
            "create_lifecycle": lifecycle.ok().flatten(),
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
            if let Err(refused) = self.require_target_control(&db, target_id, caller, "rebind") {
                return refused;
            }
            if let Err(e) = db.require_local_execution(target_id) {
                return KjResult::Err(format!("kj context rebind: {e}"));
            }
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

        // A converted character's grants come from its authority file, so
        // there is nothing for the create lifecycle to assign: realize the
        // binding from the file and run no rc script.
        let converted = {
            let db = self.kernel_db().lock();
            match db.context_authority_table(target_id) {
                Ok(Some(table)) => db.realized_binding(target_id, &table).map(|b| Some((b, table.grants))),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        };
        match converted {
            Ok(Some((binding, file_grants))) => {
                if let Err(e) = self.kernel().broker().set_binding_with_basis(target_id, binding, &file_grants).await {
                    return KjResult::Err(format!("kj context rebind: {e}"));
                }
                return KjResult::ok(format!(
                    "rebound context {} from its character's authority file; no rc create lifecycle ran, \
                     so no tools are loaded: `kj tool load` what it needs",
                    target_id.short()
                ));
            }
            Ok(None) => {}
            Err(e) => return KjResult::Err(format!("kj context rebind: {e}")),
        }

        match self.rebind_loadout(target_id, row.forked_from, &admission, caller).await {
            Ok(true) => match self.bound_with_nothing_loaded(target_id, caller.inv.principal_id).await {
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
            let default_ws = match db.get_or_create_default_workspace(caller.inv.principal_id) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context scratch: {e}")),
            };
            // Scratch answers to the root console above the context that
            // asked for it, else the only live root's.
            let supervisor = match db.default_console_for(caller.inv.context_id) {
                Ok(console) => console,
                Err(e) => return KjResult::Err(format!("kj context scratch: {e}")),
            };
            let row = ContextRow {
                context_id: new_id,
                label: Some(SCRATCH_LABEL.to_string()),
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.inv.principal_id,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: Some(supervisor), persona: None, board_id: None,
            };
            if let Err(e) = db.insert_placed_context(&row, default_ws) {
                return KjResult::Err(format!("kj context scratch: {e}"));
            }
        }
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(new_id, Some(SCRATCH_LABEL), None, caller.inv.principal_id) {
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
        match self.kernel_db().lock().context_authority(target, caller.inv.actor_id, act) {
            Ok(rule) => rule,
            Err(e) => Err(format!("could not check authority to {}: {e}", act.as_str())),
        }
    }

    /// The authority rule for a verb nested in an rc lifecycle, with the
    /// context whose lifecycle runs as the actor: passes only when the
    /// target's supervisor is that context (its actor, such as a judge shadow).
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
            let Some(seat) = caller.inv.context_id else {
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
            if row.supervisor_ctx == Some(seat) {
                return Ok(Ok(()));
            }
            let seat_label = db.get_context(seat)?.and_then(|r| r.label).unwrap_or_else(|| seat.short());
            let target_label = row.label.unwrap_or_else(|| target.short());
            Ok(Err(format!(
                "{seat_label}'s rc lifecycle may {} only its own actors, and {target_label} is not one",
                act.as_str()
            )))
        })();
        match checked {
            Ok(rule) => rule,
            Err(e) => Err(format!("could not check authority to {}: {e}", act.as_str())),
        }
    }

    /// `kj context set <ctx> [--cwd path] [--env KEY=VALUE]`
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

        // Enforce governed-target authority on `target_id` for all `context set`
        // mutations (including `--cwd`, `--env`, and `--guardian`), so `House` or
        // `Operator` cannot mutate another lineage's readable context.
        if !caller.privileged {
            let db = self.kernel_db().lock();
            if let Err(refused) = self.require_target_control(&db, target_id, caller, "set") {
                return refused;
            }
            cfg.configure_guard = Some(ConfigureGuard {
                actor_id: caller.inv.actor_id,
                principal_id: caller.inv.principal_id,
                acts_as_owner: self.kernel().session_acts_as_owner(caller.inv.session_id),
                holds_other_key: self.kernel().session_holds_other_key(caller.inv.session_id),
            });
        }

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
            cfg.egress = Some(EgressAssignment { allow, deny, caller_actor: caller.inv.actor_id });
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
                let text = format_fork_lineage(&lineage, caller.inv.context_id, &bound);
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
    /// Everything that refuses an archive of `target_id` before its lifecycle
    /// runs.
    fn context_archive_check(&self, target_id: ContextId, target_label: &str, caller: &KjCaller) -> Result<(), KjResult> {
        let person = match self.caller_is_live_root(caller) {
            Ok(person) => person,
            Err(e) => return Err(KjResult::Err(format!("kj context archive: {e}"))),
        };
        if !person && let Err(denied) = self.require_cap(caller, crate::mcp::Capability::Operator, "context") {
            let direct_actor = self.kernel_db().lock().may_archive_direct_actor(target_id, caller.inv.context_id, caller.inv.actor_id);
            match direct_actor {
                Ok(true) => {}
                Ok(false) if self.is_enrolled_own_seat(caller, target_id) => {}
                Ok(false) => return Err(denied),
                Err(e) => return Err(KjResult::Err(format!("kj context archive: could not check the supervisor edge: {e}"))),
            }
        }
        if let Err(why) = self.archive_refusal(target_id) {
            return Err(KjResult::Err(format!("kj context archive: {why}")));
        }
        // Only the person whose console it is archives the console, while
        // that person is a live root; after that, any live person may. The
        // archive write checks it again and clears the pointer.
        match self.kernel_db().lock().console_archive_refusal(target_id, caller.inv.actor_id) {
            Ok(None) => {}
            Ok(Some(why)) => return Err(KjResult::Err(format!("kj context archive: refused — {why}"))),
            Err(e) => return Err(KjResult::Err(format!("kj context archive: {e}"))),
        }
        // A nested archive from an rc lifecycle (an archive bucket retiring
        // its context's actor) is checked with the seat — the context whose
        // lifecycle runs — as the actor, not whoever started the lifecycle:
        // the seat may archive only its own actor.
        let in_rc_lifecycle = caller.privileged && caller.inv.rc_depth > 0;
        let authority = if in_rc_lifecycle {
            self.require_lifecycle_authority(target_id, caller, crate::kernel_db::GovernedAct::Archive)
        } else {
            self.require_authority(target_id, caller, crate::kernel_db::GovernedAct::Archive).map(|_| ())
        };
        // A lineage with no live root has nobody above it to archive it, so
        // any live person may. A broken lineage (a supervisor cycle, a missing
        // supervisor) is a fault and refuses.
        let authority = match authority {
            Err(refusal) if person && !in_rc_lifecycle => match self.kernel_db().lock().live_lineage_root(target_id) {
                Ok(None) => Ok(()),
                Ok(Some(_)) => Err(refusal),
                Err(e) => Err(format!("could not read the lineage root of {target_label}: {e}")),
            },
            other => other,
        };
        if let Err(refusal) = authority {
            return Err(KjResult::Err(format!("kj context archive: {refusal}")));
        }

        match self.kernel_db().lock().held_drift_refusal(target_id) {
            Ok(None) => {}
            Ok(Some(why)) => return Err(KjResult::Err(format!("kj context archive: {why}"))),
            Err(e) => return Err(KjResult::Err(format!("kj context archive: {e}"))),
        }
        Ok(())
    }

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
        if let Err(refused) = self.context_archive_check(target_id, &target_label, caller) {
            return refused;
        }
        if let Err(e) = self.run_archive_lifecycle(target_id, caller).await {
            return KjResult::Err(format!("kj context archive: {target_label} stays live: {e}"));
        }

        let (archived, shadows) = {
            let db = self.kernel_db().lock();
            match db.archive_with_shadows_by(target_id, Some(caller.inv.actor_id)) {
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
        self.archived_membership_changed(
            std::iter::once(target_id).chain(archived.shadows.iter().copied()),
        );
        if archived.swept_asks > 0 {
            crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        }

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
            return Err(format!("{} was cancelled", kaijutsu_types::ARCHIVE_LIFECYCLE_FAULT));
        }
        lifecycle.map_err(|e| format!("{} could not settle: {e}", kaijutsu_types::ARCHIVE_LIFECYCLE_FAULT))
    }

    /// `kj context archive --children [<parent>] [--performer <character>]`:
    /// archive each live child of the parent (a context forked from it),
    /// optionally only those one character performs, each through
    /// [`Self::context_archive`].
    /// The live children `kj context archive --children` archives.
    fn archive_children_targets(
        &self,
        parent_ref: Option<&str>,
        performer: Option<&str>,
        caller: &KjCaller,
    ) -> Result<Vec<ContextRow>, String> {
        let db = self.kernel_db().lock();
        let performer = match performer.map(|name| db.get_character_by_name(name).map(|row| (name, row))).transpose() {
            Ok(None) => None,
            Ok(Some((_, Some(row)))) => Some(row.principal_id),
            Ok(Some((name, None))) => return Err(format!(
                "kj context archive --children: no character named '{name}'; `kj character list` names them"
            )),
            Err(e) => return Err(format!("kj context archive --children: {e}")),
        };
        let parent = super::refs::resolve_context_arg(parent_ref, caller, &db)
            .map_err(|e| format!("kj context archive --children: {e}"))?;
        let children = db.fork_children(parent).map_err(|e| format!("kj context archive --children: {e}"))?;
        Ok(children.into_iter().filter(|c| performer.is_none_or(|p| c.performer == Some(p))).collect())
    }

    /// What `kj context archive` and `retag` refuse before they ask to confirm.
    pub(super) fn context_destroy_refusal(&self, argv: &[String], caller: &KjCaller) -> Option<KjResult> {
        let command = super::try_parse_cached::<ContextArgs, _, _>(argv).ok()?.command;
        if let Err(refused) = self.require_context_mutation(&command, caller) {
            return Some(refused);
        }
        let targets = match command {
            ContextCommand::Archive { context: Some(context), children: false, .. } => {
                let db = self.kernel_db().lock();
                let id = super::refs::resolve_context_arg(Some(context.as_str()), caller, &db).ok()?;
                vec![db.get_context(id).ok()??]
            }
            ContextCommand::Archive { context, children: true, performer } => {
                self.archive_children_targets(context.as_deref(), performer.as_deref(), caller).ok()?
            }
            _ => return None,
        };
        targets.into_iter().find_map(|row| {
            let label = row.label.clone().unwrap_or_else(|| row.context_id.short());
            self.context_archive_check(row.context_id, &label, caller).err()
        })
    }

    async fn context_archive_children(
        &self,
        parent_ref: Option<&str>,
        performer: Option<&str>,
        caller: &KjCaller,
    ) -> KjResult {
        let children = match self.archive_children_targets(parent_ref, performer, caller) {
            Ok(children) => children,
            Err(why) => return KjResult::Err(why),
        };
        let mut archived = Vec::new();
        for child in children {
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


    /// Whether `target` is the own seat of the enrolled agent key making this
    /// call: live, performed by its character, under its owner, and not the
    /// console it works from.
    fn is_enrolled_own_seat(&self, caller: &KjCaller, target: ContextId) -> bool {
        let Some(bootstrap) = self.enrolled_bootstrap(caller) else { return false };
        let db = self.kernel_db().lock();
        let seat = matches!(db.get_context(target), Ok(Some(row)) if !row.is_archived() && row.performer == Some(bootstrap.agent));
        seat && target != bootstrap.console
            && matches!(db.live_lineage_root(target), Ok(Some(root)) if root == bootstrap.owner)
    }

    /// Whether the caller's actor is a live root character: a person's
    /// hands, which carry root privilege into any context.
    fn caller_is_live_root(&self, caller: &KjCaller) -> Result<bool, String> {
        let sheet = self.kernel_db().lock().get_character(caller.inv.actor_id)
            .map_err(|e| format!("could not read the caller's character sheet: {e}"))?;
        Ok(sheet.is_some_and(|sheet| sheet.root && sheet.retired_at.is_none()))
    }

    /// Check placement/conclude authority (`docs/character.md`).
    ///
    /// - Live root characters need no capability and may act on anything except
    ///   concluding a root console or touching another live root's console.
    /// - Console callers need Operator and cannot demote/conclude root consoles or the console.
    /// - Other seats need Operator and cannot act on root consoles, the console, or their own contexts.
    ///
    /// Note: `who_answers_for` below builds the refusal suffix naming the supervisor holder / lineage root.
    fn who_answers_for(&self, caller: &KjCaller) -> String {
        let Some(here) = caller.inv.context_id else { return String::new() };
        let db = self.kernel_db().lock();
        let holder = db.supervisor_holder(here).ok().flatten().map(|(_, performer)| performer);
        let root = db.lineage_root(here).ok();
        let mut names = Vec::new();
        if let Some(holder) = holder {
            names.push(format!("{}, who performs this context's supervisor", db.name_for(holder)));
        }
        if let Some(root) = root.filter(|root| Some(*root) != holder) {
            names.push(format!("{}, this context's lineage root", db.name_for(root)));
        }
        names.into_iter().map(|name| format!("{name}, or ")).collect()
    }

    fn require_placement_authority(&self, verb: &str, target_id: ContextId, caller: &KjCaller) -> Result<(), KjResult> {
        let (row, target_is_root, console_owner, in_console) = {
            let db = self.kernel_db().lock();
            type PlacementAuthorityRow = (ContextRow, bool, Option<(PrincipalId, String, bool)>, bool);
            let read = || -> KernelDbResult<Option<PlacementAuthorityRow>> {
                let Some(row) = db.get_context(target_id)? else { return Ok(None) };
                let target_is_root = db.is_root_console(target_id)?;
                let owner = match db.console_owner(target_id)? {
                    Some(owner) => Some((owner, db.name_for(owner), db.is_live_person(owner)?)),
                    None => None,
                };
                let in_console = match caller.inv.context_id {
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
            if row.performer == Some(caller.inv.actor_id) {
                return refuse(format!(
                    "{name} is this context or one its performer plays, and no performer may {verb} its own context. \
                     To have it done, ask the console: `kj drift push console '<request>'`"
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
                 refuses drifts. To start its history fresh, run kj context rotate '{name}'"
            ));
        }
        if verb != "promote" {
            match &console_owner {
                Some((owner, owner_name, true)) if caller.inv.actor_id != *owner => {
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
            self.membership_changed();
            KjResult::ok(format!("concluded {}", target_id.short()))
        } else {
            KjResult::ok(format!("{} already concluded", target_id.short()))
        }
    }

    /// Moving a pin can also unpromote a different context. Check both
    /// permissions and refuse to displace a replacement that was not checked.
    async fn context_promote(&self, ctx_ref: &str, slot: Option<u8>, caller: &KjCaller) -> KjResult {
        let (target_id, occupant) = {
            let db = self.kernel_db().lock();
            let target = match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context promote: {e}")),
            };
            let occupant = match slot.map(|n| db.pinned_context(n)).transpose() {
                Ok(id) => id.flatten().filter(|old| *old != target),
                Err(e) => return KjResult::Err(format!("kj context promote: {e}")),
            };
            (target, occupant)
        };
        if let Err(denied) = self.require_placement_authority("promote", target_id, caller) {
            return denied;
        }
        if let Some(old) = occupant
            && let Err(denied) = self.require_placement_authority("demote", old, caller)
        {
            let why = denied.message().trim_start_matches("kj context demote: ").trim_start_matches("refused — ");
            return KjResult::Err(format!("kj context promote: cannot displace {}: {why}", old.short()));
        }

        let promotion = self.kernel_db().lock().in_transaction(|db| {
            let promotion = db.promote_context_to_slot(target_id, slot)?;
            if promotion.displaced.is_some() && promotion.displaced != occupant {
                return Err(KernelDbError::Validation(format!(
                    "slot {} changed during promotion; check `kj context list` and try again", promotion.slot
                )));
            }
            Ok(promotion)
        });
        let promotion = match promotion {
            Ok(promotion) => promotion,
            Err(e) => return KjResult::Err(format!("kj context promote: {e}")),
        };
        let label = target_id.short();
        let message = match promotion.outcome {
            PromoteOutcome::Promoted => format!("promoted {label}"),
            PromoteOutcome::AlreadyPromoted => format!("{label} already promoted"),
            PromoteOutcome::Resurrected { concluded } => {
                // Conclusion survives the archive; restore the same state in the router.
                let state = if concluded { ContextState::Concluded } else { ContextState::Live };
                let _ = self.drift_router().write().set_state(target_id, state);
                format!("resurrected {label} from the archive — promoted")
            }
        };
        self.kernel().hud().restore(target_id);
        if promotion.outcome != PromoteOutcome::AlreadyPromoted {
            self.membership_changed();
        }
        let displaced = promotion.displaced.map(|old| format!("; unpinned {} (automatic placement)", old.short())).unwrap_or_default();
        KjResult::ok(format!("{message} in slot {}{displaced}", promotion.slot))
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
                "kj context demote '{ctx_ref}' archives it, because it is already demoted; re-run with --confirm"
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

        let (outcome, archived) = {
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
            match db.demote_context_with_shadows(target_id, archiving, Some(caller.inv.actor_id)) {
                Ok(v) => v,
                Err(e) => return KjResult::Err(format!("kj context demote: {e}")),
            }
        };
        let shadow_ids = archived.shadows.clone();
        self.archived_in_router(archived.shadows);
        if archived.swept_asks > 0 {
            crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        }

        if outcome != DemoteOutcome::Archived {
            self.membership_changed();
        }
        match outcome {
            DemoteOutcome::Unpromoted => KjResult::ok(format!(
                "{} unpromoted (automatic placement)",
                target_id.short()
            )),
            DemoteOutcome::Demoted => KjResult::ok(format!("demoted {}", target_id.short())),
            DemoteOutcome::Archived => {
                self.archived_in_router(std::iter::once(target_id));
                self.archived_membership_changed(
                    std::iter::once(target_id).chain(shadow_ids),
                );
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
    /// Require that `caller` performs `target_id`, owns it with a verified user
    /// key, or governs it along `contexts.senpai_ctx` (`SupervisorHolder` or
    /// `LineageRoot` without a non-user key). Used by `context set`, `pause`,
    /// `resume`, and `rebind` so callers cannot mutate another lineage's context.
    fn require_target_control(
        &self,
        db: &KernelDb,
        target_id: ContextId,
        caller: &KjCaller,
        verb: &str,
    ) -> Result<(), KjResult> {
        if caller.privileged {
            return Ok(());
        }
        let row = db
            .get_context(target_id)
            .map_err(|e| KjResult::Err(format!("kj context {verb}: {e}")))?
            .ok_or_else(|| {
                KjResult::Err(format!(
                    "kj context {verb}: context {} not found",
                    target_id.short()
                ))
            })?;
        if row.performer == Some(caller.inv.actor_id) {
            return Ok(());
        }
        if self.kernel().session_acts_as_owner(caller.inv.session_id)
            && db
                .live_lineage_root(target_id)
                .map_err(|e| KjResult::Err(format!("kj context {verb}: {e}")))?
                == Some(caller.inv.principal_id)
        {
            return Ok(());
        }
        let governs = match db
            .context_authority(target_id, caller.inv.actor_id, crate::kernel_db::GovernedAct::Move)
            .map_err(|e| KjResult::Err(format!("kj context {verb}: {e}")))?
        {
            Ok(crate::kernel_db::Authority::LineageRoot) => {
                !self.kernel().session_holds_other_key(caller.inv.session_id)
            }
            Ok(_) => true,
            Err(_) => false,
        };
        if governs {
            Ok(())
        } else {
            Err(KjResult::Err(format!(
                "kj context {verb}: denied — context {} is outside this caller's governed lineage",
                target_id.short()
            )))
        }
    }

    async fn context_pause(&self, ctx_ref: &str, caller: &KjCaller, paused: bool) -> KjResult {
        let verb = if paused { "pause" } else { "resume" };
        let target_id = {
            let db = self.kernel_db().lock();
            let target_id = match super::refs::resolve_context_arg(Some(ctx_ref), caller, &db) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context {verb}: {e}")),
            };
            if let Err(refused) = self.require_target_control(&db, target_id, caller, verb) {
                return refused;
            }
            target_id
        };

        {
            let db = self.kernel_db().lock();
            if let Err(e) = db.set_context_paused(target_id, paused) {
                return KjResult::Err(format!("kj context {verb}: {e}"));
            }
        }
        self.membership_changed();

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

/// The context a `--supervisor` value names. An empty value refuses: the shared
/// reference resolver would read it as the current context. With
/// `include_archived`, a label or id prefix that matches no live context also
/// searches the archived ones.
fn resolve_supervisor_arg(
    arg: &str,
    caller: &KjCaller,
    db: &KernelDb,
    include_archived: bool,
) -> Result<ContextId, String> {
    if arg.is_empty() {
        return Err("--supervisor needs a context".to_string());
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
    /// `kj context set [<ctx>] --supervisor <supervisor-ctx>`: every check and the
    /// write run under one lock and one transaction.
    async fn context_set_supervisor(&self, context: Option<&str>, supervisor: &str, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let moved = (|| -> Result<(ContextRow, ContextRow), String> {
            let (target, _) = resolve_character_arg(context, caller, &db)?;
            let supervisor = resolve_supervisor_arg(supervisor, caller, &db, false)?;
            db.in_transaction(|db| Ok(set_supervisor(db, target, supervisor, caller)))
                .map_err(|e| e.to_string())?
        })();
        match moved {
            Ok((row, supervisor)) => {
                self.membership_changed();
                KjResult::ok_with_data(
                    format!("{} now answers to {}", context_line(&db, &row), context_line(&db, &supervisor)),
                    serde_json::json!({ "context": context_json(&db, &row), "supervisor": context_json(&db, &supervisor) }),
                )
            }
            Err(e) => KjResult::Err(format!("kj context set --supervisor: {e}")),
        }
    }
}


impl KjDispatcher {

    /// Wake parked `kj context status --wait` callers after a membership or
    /// tracked-state change (create, archive, reparent, promote, pause).
    pub(super) fn membership_changed(&self) {
        self.kernel().notify_context_membership_changed();
    }

    /// As [`Self::membership_changed`], and drop status baselines/cursors
    /// scoped to contexts that just left the live set.
    pub(super) fn archived_membership_changed(&self, archived: impl IntoIterator<Item = ContextId>) {
        for id in archived {
            self.kernel().prune_context_status_for_context(id);
        }
        self.membership_changed();
    }

    /// Mark `archived` contexts archived in the drift router, so it agrees
    /// with their rows and frees their labels, and detach them from the beat
    /// scheduler, which holds no archived context on a track.
    pub(crate) fn archived_in_router(&self, archived: impl IntoIterator<Item = ContextId>) {
        let archived: Vec<ContextId> = archived.into_iter().collect();
        for &id in &archived {
            self.kernel().hud().forget(id);
            self.kernel().blocks().forget_commit_counter(id);
            self.detach_from_scheduler_unacked(id);
        }
        let mut drift = self.drift_router().write();
        for id in archived {
            let _ = drift.set_state(id, ContextState::Archived);
        }
    }

    /// The tracks `context` is bound to, from its persisted attachment rows.
    pub(super) fn attached_tracks(&self, context: ContextId) -> Result<Vec<String>, String> {
        let rows = self.kernel_db().lock().list_attachments_for_context(context)
            .map_err(|e| format!("could not read {}'s track attachments: {e}", context.short()))?;
        Ok(rows.into_iter().map(|row| row.track_id).collect())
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


}

/// The guardian bound over `context`, by its bindings and its supervisor
/// chain: its name, and whether it can judge. `gate.toml`'s fallback is left
/// out, since a move does not change it.
fn judge_of(db: &KernelDb, context: ContextId) -> KernelDbResult<Option<(bool, String)>> {
    use crate::model_resolution::GuardianLookup;
    Ok(match crate::model_resolution::resolve_guardian(db, context)? {
        GuardianLookup::None => None,
        GuardianLookup::Resolved(resolved) => Some((true, resolved.guardian_name)),
        GuardianLookup::Misconfigured { guardian_name, .. } => Some((false, guardian_name)),
    })
}

/// The checks and the write behind `kj context set --supervisor`, inside the caller's
/// transaction. The inner `Err` is the refusal.
fn set_supervisor(
    db: &KernelDb,
    target: ContextId,
    supervisor: ContextId,
    caller: &KjCaller,
) -> Result<(ContextRow, ContextRow), String> {
    let row = db.get_context(target).map_err(|e| e.to_string())?
        .ok_or_else(|| format!("context {} has no row", target.short()))?;
    if db.is_root_console(target).map_err(|e| e.to_string())? {
        return Err(format!(
            "{} is a root console, the top of its lineage, and has no supervisor to move to; `kj context rotate` replaces it",
            db.context_name(target)
        ));
    }
    if let Some(kind) = db.shadow_kind(&row).map_err(|e| e.to_string())? {
        return Err(format!(
            "{} is a {kind} shadow, which answers to the context it shadows; archive it with that context instead",
            db.context_name(target)
        ));
    }
    let supervisor_row = db.get_context(supervisor).map_err(|e| e.to_string())?
        .ok_or_else(|| format!("supervisor {} has no row", supervisor.short()))?;
    db.context_authority(target, caller.inv.actor_id, GovernedAct::Move).map_err(|e| e.to_string())??;
    db.may_place_under(supervisor, caller.inv.actor_id).map_err(|e| e.to_string())??;
    if supervisor_row.is_archived() {
        return Err(format!(
            "{} is archived; a context answers to a live supervisor, or `kj context promote` it first",
            db.context_name(supervisor)
        ));
    }
    // The holder is the supervisor's performer, or the nearest performer above it.
    let holder = match supervisor_row.performer {
        Some(performer) => Some(performer),
        None => db.supervisor_holder(supervisor).map_err(|e| e.to_string())?.map(|(_, performer)| performer),
    };
    let live = match holder {
        Some(holder) => db.get_character(holder).map_err(|e| e.to_string())?.is_some_and(|c| c.retired_at.is_none()),
        None => false,
    };
    if !live {
        return Err(format!(
            "{} has no live holder: its character is retired or it has none, so nobody would answer for {}",
            db.context_name(supervisor), db.context_name(target)
        ));
    }
    // An ask raised in the moved context, or in a context below it, may
    // climb through it, so it blocks the move.
    let mut below = vec![target];
    let mut next = 0;
    while next < below.len() {
        for actor in db.actors_of(below[next]).map_err(|e| e.to_string())? {
            if !below.contains(&actor) {
                below.push(actor);
            }
        }
        next += 1;
    }
    let pending = db.list_unresolved_asks().map_err(|e| e.to_string())?;
    if pending.iter().any(|ask| below.iter().any(|c| ask.context_id.as_slice() == c.as_bytes())) {
        return Err(format!("settle or cancel the pending asks of {} before moving it", db.context_name(target)));
    }
    db.set_context_supervisor(target, Some(supervisor)).map_err(|e| e.to_string())?;
    let moved = db.get_context(target).map_err(|e| e.to_string())?.unwrap_or(row);
    Ok((moved, supervisor_row))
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
            | Self::Status { .. }
            | Self::WakeStatus { .. }
            | Self::Turns { .. }
            | Self::Prompt { .. }
            | Self::Current
            | Self::Log { .. }
            | Self::Rotate { dry_run: true, .. } => Effect::Read,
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
            | Self::WakeCancel { .. }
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
            "unknown ({}: `kj price set '<backend>/<model>' --input '<$/M>' --output '<$/M>'`, \
             or `kj price set-tool '<backend>' '<tool>' --per-call '<$>'`)",
            unpriced(n)
        ),
        (_, n) => format!("at least {amount} ({}, {}: `kj price list`)", priced(cost.priced_calls), unpriced(n)),
    }
}

/// How many recent turns `kj context rotate --compact` carries by default.
const DEFAULT_ROTATE_KEEP: usize = 6;


#[cfg(test)]
pub(crate) mod tests {
    use super::{insert_new_context_checked, ContextConfig, EgressAssignment, CharacterPlacement};
    use crate::kj::KjResult;
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{ContextId, ContextState, PrincipalId};

    pub(crate) fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn reply_wake_help_names_the_source_of_the_id() {
        let d = test_dispatcher_rc().await;
        let caller = test_caller();
        for verb in ["wake-status", "wake-cancel"] {
            let result = d.dispatch(&argv(&["context", verb, "--help"]), &caller).await;
            assert!(result.is_ok(), "{result:?}");
            let help = result.message().split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(help.contains("Full wake ID from `kj yield --wake-on '@replies'`"), "{help}");
        }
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
        let root = register_context(&d, Some("ann"), None, principal);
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
            .map(|(_, l)| ["newcomer", "kid-a", "kid-b", "parent", "ann"].into_iter().find(|n| l.contains(n)).unwrap())
            .collect();
        assert_eq!(labels, ["ann", "parent", "kid-a", "kid-b", "newcomer"], "{}", result.message());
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
            .create_document(ctx_id, crate::DocKind::Conversation, None)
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
        assert_eq!(d.kernel_db().lock().supervisor_of(scratch.context_id).unwrap(), Some(console), "scratch answers to the only live root's console");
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
    async fn the_supervisor_holder_can_change_the_egress_list_when_the_lineage_root_is_retired() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (coder, "coder")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal_id, name)
                }).unwrap();
            }
        }
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("explicit-reviewer"), coder);
        {
            let db = d.kernel_db().lock();
            db.assign_test_review(context, Some(coder), Some(lead)).unwrap();
            db.conn_for_ledger().execute(
                "UPDATE characters SET retired_at = 1 WHERE principal_id = ?1",
                [ann.as_bytes().as_slice()],
            ).unwrap();
        }
        // The test is the egress authority a supervisor holder has, not a loadout: the
        // holder performs nothing here, so the control plane runs the verb for it.
        let lead_caller = crate::kj::KjCaller { privileged: true, ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(lead, Some(context), kaijutsu_types::SessionId::new())) };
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
        for flag in [vec![s("--reviewer"), s("ann")], vec![s("--clear-reviewer")], vec![s("--director"), s("ann")]] {
            let mut argv = vec![s("context"), s("set"), s(".")];
            argv.extend(flag.clone());
            let result = d.dispatch(&argv, &caller).await;
            assert!(!result.is_ok(), "{flag:?}");
            assert!(result.message().contains("unexpected argument"), "{flag:?}: {}", result.message());
        }
    }

    /// A context with no performer (a hub, a handoff log) routes its asks to
    /// the holder of its supervisor; `kj context info` shows that reviewer, not an error.
    #[tokio::test]
    async fn context_info_shows_the_reviewer_of_a_context_with_no_performer() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let root = crate::kj::test_helpers::register_root_context(&d);
        let bare = register_context(&d, Some("no-performer"), Some(root), ann);
        d.kernel_db().lock().set_context_supervisor(bare, Some(root)).unwrap();
        assert_eq!(d.kernel_db().lock().get_context(bare).unwrap().unwrap().performer, None, "precondition");
        let caller = crate::kj::test_helpers::caller_with_context(bare);

        let result = d.dispatch(&[s("context"), s("info"), s(".")], &caller).await;

        assert!(result.is_ok(), "{}", result.message());
        assert!(!result.message().contains("Reviewer error"), "{}", result.message());
        assert!(result.message().contains("Reviewer: ann (supervisor)"), "{}", result.message());
        let KjResult::Ok { data: Some(data), .. } = result else { panic!("context info has data") };
        assert_eq!(data["reviewer_name"], "ann");
        assert_eq!(data["reviewer_error"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn context_info_keeps_metadata_when_the_supervisor_holder_is_retired() {
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let retired = PrincipalId::new();
        let context = register_context(&d, Some("broken-review"), None, owner);
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                retired_at: Some(1),
                ..character_row(retired, "retired")
            }).unwrap();
            db.assign_test_review(context, Some(owner), Some(retired)).unwrap();
        }
        let caller = crate::kj::KjCaller::new(crate::invocation::Invocation::new(owner, Some(context), kaijutsu_types::SessionId::new()));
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
        let ann = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(amy_id, None, kaijutsu_types::SessionId::new()))
        };
        let coder = PrincipalId::new();
        let lead = PrincipalId::new();
        for (principal_id, name) in [(coder, "coder"), (lead, "lead")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(principal_id, name)
            }).unwrap();
        }
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-authority"), coder);
        let ann = crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: Some(context), ..ann.inv.clone() }, ..ann };
        d.kernel_db().lock().assign_test_review(context, Some(coder), Some(lead)).unwrap();

        // The played-by character cannot widen its own egress list.
        let coder_call = ann.clone().with_actor(coder, Some(lead));
        let refused = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &coder_call).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("may change its egress list"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_context_egress(context).unwrap().is_empty());

        // The context's effective reviewer (lead) may.
        let lead_call = ann.clone().with_actor(lead, None);
        let allowed = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")], &lead_call).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);

        // The lineage root (ann) may too.
        let allowed = d.dispatch(&[s("context"), s("set"), s("."), s("--egress-allow"), s("example.org")], &ann).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        assert_eq!(
            d.kernel_db().lock().list_context_egress(context).unwrap(),
            vec!["crates.io".to_string(), "example.org".to_string()],
        );
    }

    /// The holder of a context's supervisor may widen its egress list.
    #[tokio::test]
    async fn context_set_egress_allow_is_permitted_for_the_supervisor_holder() {
        let d = test_dispatcher().await;
        let amy_id = test_reviewer_principal();
        let director = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("banto".into()),
            ..character_row(director, "banto")
        }).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-directed"), amy_id);
        d.kernel_db().lock().assign_test_review(context, None, Some(director)).unwrap();
        let director_caller = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(director, Some(context), kaijutsu_types::SessionId::new()))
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
        let ann = test_reviewer_principal();
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        let root = crate::kj::test_helpers::register_root_context(&d);
        let context = register_context(&d, Some("stale-egress-reviewer"), Some(root), ann);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (coder, "coder")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal_id, name)
                }).unwrap();
            }
            db.assign_test_review(context, Some(coder), Some(lead)).unwrap();
        }
        let expected = d.kernel().resolve_context_review(context).await.unwrap();
        assert_eq!(expected.reviewer.principal_id, lead);
        d.kernel_db().lock().set_context_supervisor(context, Some(root)).unwrap();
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
        let ann = test_reviewer_principal();
        let banto = PrincipalId::new();
        let judge = PrincipalId::new();
        let db = d.kernel_db().lock();
        for (principal_id, name, dir) in [(banto, "banto", "banto"), (judge, "judge", "judge")] {
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some(dir.into()),
                ..character_row(principal_id, s(name))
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
            thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        }).unwrap();
        drop(db);
        let seat = crate::kj::test_helpers::register_rooted_context(&d, Some("banto-seat"), banto);
        let shadow = register_context(&d, Some("judge-banto-seat"), Some(seat), ann);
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

    /// Fixture for the authority rule: ann's console → banto's seat → a lane
    /// played by coder and a sibling lane played by sibling. Returns the
    /// lane and a caller factory (Operator, in the lane).
    fn authority_fixture(d: &crate::kj::KjDispatcher) -> (ContextId, [PrincipalId; 4], impl Fn(PrincipalId) -> crate::kj::KjCaller) {
        let ann = test_reviewer_principal();
        let [banto, coder, sibling] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        for (principal_id, name) in [(banto, "banto"), (coder, "coder"), (sibling, "sibling"), (PrincipalId::new(), "judge")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(principal_id, name)
            }).unwrap();
        }
        let seat = crate::kj::test_helpers::register_rooted_context(d, Some("banto-seat"), banto);
        let lane = register_context(d, Some("lane"), Some(seat), ann);
        let other = register_context(d, Some("other-lane"), Some(seat), ann);
        {
            let db = d.kernel_db().lock();
            db.update_performer(lane, Some(coder)).unwrap();
            db.update_performer(other, Some(sibling)).unwrap();
        }
        let caller = move |actor| crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(actor, Some(lane), kaijutsu_types::SessionId::new()))
        };
        (lane, [ann, banto, coder, sibling], caller)
    }

    /// `kj context set --egress-allow` follows the one rule: the lane's
    /// supervisor holder (banto) and its lineage root (ann) may; the lane's own
    /// performer and a sibling may not, and the refusal names the rule.
    #[tokio::test]
    async fn context_set_egress_follows_the_one_authority_rule() {
        let d = test_dispatcher().await;
        let (lane, [ann, banto, coder, sibling], caller) = authority_fixture(&d);
        let lane_ref = lane.to_hex();
        for refused in [coder, sibling] {
            for (argv, act) in [
                (vec![s("context"), s("set"), lane_ref.clone(), s("--egress-allow"), s("crates.io")], "change its egress list"),
            ] {
                let result = d.dispatch(&argv, &caller(refused)).await;
                assert!(!result.is_ok(), "{argv:?}");
                assert_eq!(result.message(), format!(
                    "kj context set: only lane ({})'s supervisor (banto) or its lineage root (ann) may {act}", lane.short()
                ));
            }
        }
        let row = d.kernel_db().lock().get_context(lane).unwrap().unwrap();
        assert_eq!(row.performer, Some(coder));
        assert!(d.kernel_db().lock().list_context_egress(lane).unwrap().is_empty());

        for (allowed, host) in [(banto, "crates.io"), (ann, "example.org")] {
            let egress = d.dispatch(&[s("context"), s("set"), lane_ref.clone(), s("--egress-allow"), s(host)], &caller(allowed)).await;
            assert!(egress.is_ok(), "{}", egress.message());
        }
        assert_eq!(d.kernel_db().lock().list_context_egress(lane).unwrap(), vec!["crates.io".to_string(), "example.org".to_string()]);
    }

    /// Rotate and archive follow the same rule. A sibling may do neither; the
    /// supervisor's holder may do both, and the lane's own performer archives it
    /// too (`a_performer_archives_its_own_context_of_any_type`).
    #[tokio::test]
    async fn rotate_and_archive_follow_the_one_authority_rule() {
        let d = test_dispatcher().await;
        let (lane, [_amy, banto, coder, sibling], caller) = authority_fixture(&d);
        let confirmed = |actor| crate::kj::KjCaller { confirmed: true, ..caller(actor) };
        let rule = |act: &str| format!("only lane ({})'s supervisor (banto) or its lineage root (ann) may {act}", lane.short());
        let rotate = d.dispatch(&[s("context"), s("rotate"), lane.to_hex()], &caller(sibling)).await;
        assert!(!rotate.is_ok());
        assert_eq!(rotate.message(), format!("kj context rotate: {}; its performer may also rotate it", rule("rotate it")));
        let _ = coder;
        let archive = d.dispatch(&[s("context"), s("archive"), lane.to_hex()], &confirmed(sibling)).await;
        assert!(!archive.is_ok());
        assert_eq!(archive.message(), format!(
            "kj context archive: only lane ({})'s supervisor (banto), its own performer (coder), or its lineage root (ann) may archive it",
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

    /// `--top` is gone (spec answer 2): `--supervisor <ctx>` names any other
    /// supervisor the caller has authority over.
    #[tokio::test]
    async fn context_create_has_no_top_flag() {
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("no-top-parent"), None, PrincipalId::new());
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("top-child"), s("--top")], &caller_with_context(parent)).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("unexpected argument '--top'"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("top-child").unwrap().is_none());
    }

    /// The new context's supervisor is the context it is created from, whatever
    /// `--parent` names: `--parent` is provenance only.
    #[tokio::test]
    async fn context_create_makes_the_callers_context_the_supervisor() {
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
        assert_eq!((default.forked_from, db.supervisor_of(default.context_id).unwrap()), (Some(caller_ctx), Some(caller_ctx)));
        let named = db.find_context_by_label("kohai-parented").unwrap().unwrap();
        assert_eq!(named.forked_from, Some(elsewhere), "--parent still sets provenance");
        assert_eq!(db.supervisor_of(named.context_id).unwrap(), Some(caller_ctx), "but the senpai is the context the create ran from");
    }

    /// A create from no context has no supervisor to name, and the kernel does
    /// not guess one: it refuses and commits nothing.
    #[tokio::test]
    async fn context_create_with_no_calling_context_refuses_instead_of_guessing_a_supervisor() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        register_context(&d, Some("only-parent"), None, principal);
        let caller = { let base = test_caller(); crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: None, ..base.inv.clone() }, ..base } };
        crate::kj::test_helpers::give_character(&d, &caller);
        let result = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("stray"), s("--parent"), s("only-parent")], &caller).await;
        assert!(!result.is_ok(), "{}", result.message());
        assert!(result.message().contains("supervisor"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("stray").unwrap().is_none());
    }

    /// A create with no current context and no `--parent` refuses
    /// instead of minting a stray root context — only `ensure_root_contexts`
    /// does that, at boot.
    #[tokio::test]
    async fn context_create_refuses_with_no_context_and_no_parent() {
        let d = test_dispatcher().await;
        let caller = { let base = test_caller(); crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: None, ..base.inv.clone() }, ..base } };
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
        let caller = { let base = test_caller(); crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: None, ..base.inv.clone() }, ..base } };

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
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(coder, "coder")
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
        let ann = test_reviewer_principal();
        let bob = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            root: true,
            ..character_row(bob, "bob")
        }).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("routed"), ann);
        let caller = |actor| crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(actor, Some(context), kaijutsu_types::SessionId::new()))
        };
        let allow = [s("context"), s("set"), s("."), s("--egress-allow"), s("crates.io")];
        let refused = d.dispatch(&allow, &caller(bob)).await;
        assert!(!refused.is_ok() && refused.message().contains("or its lineage root (ann) may change its egress list"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_context_egress(context).unwrap().is_empty());
        let by_root = d.dispatch(&allow, &caller(ann)).await;
        assert!(by_root.is_ok(), "{}", by_root.message());
        assert_eq!(d.kernel_db().lock().list_context_egress(context).unwrap(), vec!["crates.io".to_string()]);
    }

    /// A root character is a model context: a supervisor can assign it as the
    /// performer of an actor it creates, and the instance records it.
    #[tokio::test]
    async fn a_root_character_can_be_assigned_as_a_performer() {
        let d = test_dispatcher().await;
        let banto = PrincipalId::new();
        let sovereign = PrincipalId::new();
        for (principal_id, name) in [(banto, "banto"), (sovereign, "sovereign")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(principal_id, name)
            }).unwrap();
        }
        d.kernel_db().lock().update_character_root(sovereign, true).unwrap();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("banto-directed-2"), banto);
        let banto_caller = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(banto, Some(context), kaijutsu_types::SessionId::new()))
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
        let ann = PrincipalId::new();
        {
            use crate::vfs::VfsOps;
            let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc"))
                .await
                .unwrap()
                .unwrap();
            let person = crate::authority_seed::authority_template("person").expect("person authority template");
            crate::authority_seed::write_authority_file_if_absent(&rc_host, "owner", person)
                .expect("seed owner authority.toml");
        }
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(ann, "owner")
        }).unwrap();
        d.kernel_db().lock().update_character_root(ann, true).unwrap();
        let context = register_context(&d, Some("owner-root"), None, ann);
        d.kernel_db().lock().update_performer(context, Some(ann)).unwrap();
        let caller = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(ann, Some(context), kaijutsu_types::SessionId::new()))
        };
        let created = d.dispatch(&[s("context"), s("create"), s("owner"), s("--name"), s("owner-lane")], &caller).await;
        assert!(created.is_ok(), "a person performs a context under their root console: {}", created.message());
        let lane = d.kernel_db().lock().find_context_by_label("owner-lane").unwrap().expect("the context exists");
        assert_eq!(d.kernel_db().lock().context_character(lane.context_id).unwrap().unwrap().principal_id, ann);
        assert_eq!(lane.supervisor_ctx, Some(context), "it answers to the context it was opened from");
    }

    /// A person's shell child under their own root console is performed by
    /// the person and runs the person's directory, so it carries the person's
    /// whole loadout.
    #[tokio::test]
    async fn a_root_character_performs_a_shell_child_under_its_own_root() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel_db().lock().set_authority(std::sync::Arc::new(
            crate::authority::AuthorityService::from_mounts(d.kernel().vfs().clone()),
        ));
        let ann = PrincipalId::new();
        {
            use crate::vfs::VfsOps;
            let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc"))
                .await
                .unwrap()
                .unwrap();
            let person = crate::authority_seed::authority_template("person").expect("person authority template");
            crate::authority_seed::write_authority_file_if_absent(&rc_host, "owner", person)
                .expect("seed owner authority.toml");
        }
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            ..character_row(ann, "owner")
        }).unwrap();
        d.kernel_db().lock().update_character_root(ann, true).unwrap();
        let context = register_context(&d, Some("owner-root"), None, ann);
        d.kernel_db().lock().update_performer(context, Some(ann)).unwrap();
        let caller = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(ann, Some(context), kaijutsu_types::SessionId::new()))
        };
        let created = d.dispatch(
            &[s("context"), s("create"), s("owner"), s("--name"), s("owner-root-shell")],
            &caller,
        ).await;
        assert!(created.is_ok(), "a root performs its own shell child: {}", created.message());
        let shell = d.kernel_db().lock().find_context_by_label("owner-root-shell").unwrap().expect("the shell exists");
        assert_eq!(d.kernel_db().lock().context_character(shell.context_id).unwrap().unwrap().principal_id, ann);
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
    /// `ann`, `register_rooted_context`'s root character.
    #[tokio::test]
    async fn context_info_shows_the_egress_list() {
        let d = test_dispatcher().await;
        let amy_id = test_reviewer_principal();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("egress-info"), amy_id);
        let caller = crate::kj::KjCaller {
            privileged: true,
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(amy_id, Some(context), kaijutsu_types::SessionId::new()))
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
        caller.inv.context_id = None;
        let actor = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("banto".into()),
            created_at: 1,
            ..character_row(actor, s("banto"))
        }).unwrap();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(caller.inv.principal_id, s("ann"))
        }).unwrap();
        let parent = register_context(&d, Some("parent-operator"), None, caller.inv.principal_id);
        d.kernel_db().lock().update_performer(parent, Some(caller.inv.principal_id)).unwrap();
        d.kernel_db().lock().seed_test_root_console().unwrap();
        caller.inv.context_id = Some(parent);
        let note = d.dispatch(
            &[s("handoff"), s("note"), s("--for"), s("banto"), s("remember-the-operator-task")],
            &caller,
        ).await;
        assert!(note.is_ok(), "{}", note.message());
        let shell = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
            &d,
            "create-operator",
            crate::runtime::context_shell::ShellIdentity {
                requester: caller.inv.principal_id, performer: caller.inv.principal_id, reviewer: None,
                context: parent, session: caller.inv.session_id,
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
            assert_eq!(row.created_by, caller.inv.principal_id);
            assert_eq!(row.performer, Some(actor));
            id
        };
        let info = d.dispatch(&[s("context"), s("info"), s("operator")], &caller).await;
        let KjResult::Ok { data: Some(data), .. } = info else { panic!("context info data: {info:?}") };
        assert_eq!(data["performer_name"], "banto");
        let blocks = d.block_store().block_snapshots(context).unwrap();
        let instructions = crate::llm::extract_system_prompt_sections(&blocks).join("\n");
        assert!(instructions.contains("You steward active work and watch queues that need attention"), "{instructions}");
        assert!(!instructions.contains("obsolete-name"));
        assert!(!instructions.contains("remember-the-operator-task"));
        assert!(blocks.iter().any(|b| b.kind == kaijutsu_types::BlockKind::Notification
            && b.content.contains("remember-the-operator-task")), "handoff must be a notification");
        assert!(blocks.iter().filter(|b| b.role == kaijutsu_types::Role::System)
            .all(|b| b.id.principal_id == caller.inv.principal_id), "rc authorship stays with requester");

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
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            created_at: 1,
            root: true,
            ..character_row(caller.inv.principal_id, s("ann"))
        }).unwrap();
        let root = register_context(&d, Some("ann"), None, caller.inv.principal_id);
        d.kernel_db().lock().assign_test_review(root, Some(caller.inv.principal_id), None).unwrap();
        caller.inv.context_id = Some(root);
        for (index, name) in ["two words", "O'Brien", "null", "$literal", "1.0"].into_iter().enumerate() {
            let actor = PrincipalId::new();
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("banto".into()),
                created_at: 1,
                ..character_row(actor, s(name))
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
                    requester: caller.inv.principal_id, performer: caller.inv.principal_id, reviewer: None,
                    context: id, session: caller.inv.session_id,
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
        let ann = test_reviewer_principal();
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(coder, s("coder"))
        }).unwrap();
        crate::kj::test_helpers::register_rooted_context(&d, Some("assign-parent"), ann);
        // A caller context with no binding row holds no capability.
        let bare = ContextId::new();
        {
            let db = d.kernel_db().lock();
            let ws = db.get_or_create_default_workspace(ann).unwrap();
            db.insert_context_with_document(&crate::kernel_db::ContextRow {
                label: Some(s("bare-caller")),
                created_at: 1,
                ..context_row(bare, ann)
            }, ws).unwrap();
        }
        let caller = caller_with_context(bare).with_actor(ann, None);
        let refused = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("assign-lane"), s("--parent"), s("assign-parent")], &caller).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("operator"), "{}", refused.message());
        assert!(d.kernel_db().lock().resolve_context("assign-lane").is_err(), "a refusal creates nothing");
        let plain = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("plain-lane"), s("--parent"), s("assign-parent")], &caller).await;
        assert!(!plain.is_ok(), "creating needs operator with no performer too (`docs/approval-identity.md`)");
        assert!(plain.message().contains("operator"), "{}", plain.message());
        assert!(d.kernel_db().lock().resolve_context("plain-lane").is_err());
    }

    /// Assigning a performer makes that character accountable to the caller, who
    /// directs the new context, so only a live character may assign one.
    #[tokio::test]
    async fn context_create_as_requires_a_live_character_caller() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let coder = PrincipalId::new();
        let ghost = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(coder, s("coder"))
        }).unwrap();
        let parent = crate::kj::test_helpers::register_rooted_context(&d, Some("assign-parent"), ann);
        // A supervisor must be held by someone; ann performs the parent.
        d.kernel_db().lock().update_performer(parent, Some(ann)).unwrap();
        let mut caller = test_caller();
        caller.inv.context_id = Some(parent);
        let characterless = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("ghost-lane")], &caller).await;
        assert!(!characterless.is_ok(), "{}", characterless.message());
        assert!(characterless.message().contains("character sheet"), "{}", characterless.message());

        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            retired_at: Some(2),
            ..character_row(ghost, s("ghost"))
        }).unwrap();
        let retired = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("ghost-lane")], &caller.clone().with_actor(ghost, None)).await;
        assert!(!retired.is_ok() && retired.message().contains("retired"), "{}", retired.message());
        assert!(d.kernel_db().lock().resolve_context("ghost-lane").is_err(), "a refusal creates nothing");

        let assigned = d.dispatch(&[s("context"), s("create"), s("coder"), s("--name"), s("ann-lane")], &caller.with_actor(ann, None)).await;
        assert!(assigned.is_ok(), "a live character directs what it assigns: {}", assigned.message());
    }

    #[tokio::test]
    async fn context_create_as_refuses_unknown_or_retired_without_mutation() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("as-refuses-parent"), None, principal);
        let caller = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &caller);
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            retired_at: Some(2),
            ..character_row(PrincipalId::new(), s("retired"))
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
        let ann = test_reviewer_principal();
        let performer = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: 1,
                retired_at: Some(2),
                ..character_row(performer, s("retired-between-checks"))
            }).unwrap();
        }
        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            label: Some(s("must-not-insert")),
            created_at: 1,
            ..context_row(context_id, ann)
        };
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, supervisor: None }).unwrap_err();
        assert!(error.to_string().contains("performer must name a live character"), "{error}");
        let db = d.kernel_db().lock();
        assert!(db.get_context(context_id).unwrap().is_none());
        assert!(!db.list_documents().unwrap().iter().any(|doc| doc.document_id == context_id));
    }

    #[tokio::test]
    async fn final_context_insert_rejects_a_performer_nobody_can_review() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let performer = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: 1,
                ..character_row(performer, s("reviewer-changed-after-validation"))
            }).unwrap();
        }
        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            label: Some(s("must-not-self-review")),
            created_at: 1,
            ..context_row(context_id, ann)
        };
        let top = register_context(&d, Some("held-by-performer"), None, ann);
        d.kernel_db().lock().assign_stand_in_character(top, performer).unwrap();
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, supervisor: Some(top) }).unwrap_err();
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
        let ann = d.kernel_db().lock().context_character(root).unwrap().unwrap().principal_id;
        let caller = { let base = test_caller(); crate::kj::KjCaller { confirmed: true, inv: crate::invocation::Invocation { principal_id: ann, actor_id: ann, context_id: Some(root), ..base.inv.clone() }, ..base } };
        let refused = d.dispatch(&[s("context"), s("archive"), root.to_hex()], &caller).await;
        assert!(!refused.is_ok(), "a root console was archived");
        assert!(refused.message().contains("root console") && refused.message().contains("kj context rotate"), "{}", refused.message());
        assert!(!d.kernel_db().lock().get_context(root).unwrap().unwrap().is_archived());
    }

    /// A context with no supervisor is its character's root console, which
    /// `kj character create` makes. An actor start with no supervisor refuses, and
    /// so does clearing the supervisor of a context that is not a root console.
    #[tokio::test]
    async fn only_a_root_console_has_no_supervisor() {
        let d = test_dispatcher().await;
        let performer = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(performer, s("topless"))
        }).unwrap();
        let root = register_root_context(&d);
        let lane = register_context(&d, Some("topless-lane"), Some(root), test_reviewer_principal());
        d.kernel_db().lock().update_performer(lane, Some(performer)).unwrap();
        d.kernel_db().lock().set_context_supervisor(lane, Some(root)).unwrap();
        let error = d.kernel_db().lock().set_context_supervisor(lane, None).unwrap_err();
        assert!(error.to_string().contains("root console"), "{error}");
        assert_eq!(d.kernel_db().lock().supervisor_of(lane).unwrap(), Some(root), "nothing was written");

        let context_id = ContextId::new();
        let row = crate::kernel_db::ContextRow {
            label: Some(s("topless-start")),
            created_at: 1,
            ..context_row(context_id, test_reviewer_principal())
        };
        let error = insert_new_context_checked(&d.kernel_db().lock(), &row, CharacterPlacement::Start { performer, supervisor: None }).unwrap_err();
        assert!(error.to_string().contains("root console"), "{error}");
        assert!(d.kernel_db().lock().get_context(context_id).unwrap().is_none(), "nothing was inserted");
    }

    /// A person is exempt from self-review in every context they perform.
    #[tokio::test]
    async fn a_person_starts_a_actor_under_their_console_and_rotates_it() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let ann = d.kernel_db().lock().context_character(root).unwrap().unwrap().principal_id;
        let row = |label: &str| crate::kernel_db::ContextRow {
            label: Some(label.to_string()),
            created_at: 1,
            ..context_row(ContextId::new(), ann)
        };
        let actor = row("root-kohai");
        insert_new_context_checked(&d.kernel_db().lock(), &actor, CharacterPlacement::Start { performer: ann, supervisor: Some(root) })
            .expect("a person performs a kohai under their own console");

        let successor = row("root-successor");
        insert_new_context_checked(&d.kernel_db().lock(), &successor, CharacterPlacement::Rotate { predecessor: root })
            .expect("a person rotates their own console");
    }

    /// The default supervisor, the caller's own context, follows the placing
    /// rule as `--supervisor` does: a character that neither plays that context,
    /// holds its supervisor, nor is its lineage root cannot start an actor under it.
    #[tokio::test]
    async fn context_create_under_a_context_the_caller_cannot_place_under_is_refused() {
        let d = test_dispatcher().await;
        let [owner, visitor, performer] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        for (principal_id, name) in [(owner, "owner-x"), (visitor, "visitor-x"), (performer, "performer-x")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: 1,
                ..character_row(principal_id, name)
            }).unwrap();
        }
        d.kernel_db().lock().seed_test_slot_entries(performer, &[("model", "mock", "mock-model")]).unwrap();
        let root = register_root_context(&d);
        let seat = register_context(&d, Some("owner-seat"), Some(root), test_reviewer_principal());
        d.kernel_db().lock().update_performer(seat, Some(owner)).unwrap();
        d.kernel_db().lock().set_context_supervisor(seat, Some(root)).unwrap();
        let visiting = { let base = test_caller(); crate::kj::KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: visitor, actor_id: visitor, context_id: Some(seat), ..base.inv.clone() }, ..base } };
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
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    created_at: 1,
                    ..character_row(PrincipalId::new(), s(name))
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
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            created_at: 1,
            ..character_row(PrincipalId::new(), s("typed"))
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
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            created_at: 1,
            root: true,
            ..character_row(PrincipalId::new(), s("boss"))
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
        d.kernel_db().lock().insert_character(&character_row(PrincipalId::new(), "dirless")).unwrap();

        let result = d.dispatch(&[s("context"), s("create"), s("dirless"), s("--name"), s("x")], &c).await;
        assert!(!result.is_ok(), "expected error, got: {}", result.message());
        assert!(result.message().contains("kj character set 'dirless' --rc '<dir>'"), "{}", result.message());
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

    /// `--cwd` and an invalid `--env` commit atomically (failure rolls back
    /// the entire transaction).
    #[tokio::test]
    async fn context_set_partial_failure_commits_nothing() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("atomic"), None, principal);
        assert!(d.kernel_db().lock().get_context_shell(ctx).unwrap().is_none(), "fixture starts without a cwd");

        let c = performer_caller(&d, ctx);
        let result = d
            .dispatch(
                &[
                    s("context"),
                    s("set"),
                    s("."),
                    s("--cwd"),
                    s("/"),
                    s("--env"),
                    s("1BAD=y"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "an invalid env key must fail the whole set");

        assert!(result.message().contains("1BAD"), "the env key is what failed: {}", result.message());
        assert!(
            d.kernel_db().lock().get_context_shell(ctx).unwrap().is_none(),
            "the cwd must not be committed when a later field fails"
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
            .create_document(ctx, crate::DocKind::Conversation, None)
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
        let c = performer_caller(&d, ctx);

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
        let c = performer_caller(&d, ctx);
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
            .create_document(ctx, crate::DocKind::Conversation, None)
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
        let c = performer_caller(&d, ctx);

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
            .create_document(ctx, crate::DocKind::Conversation, None)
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
        let c = performer_caller(&d, ctx);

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
        let parent = register_context(&d, Some("parent"), None, principal);
        register_context(&d, Some("doomed"), Some(parent), principal);

        // A caller who may archive it, and has not confirmed.
        let mut c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        c.confirmed = false;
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

        let c = performer_caller(&d, ctx);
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

        let c = performer_caller(&d, home);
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

        let c = performer_caller(&d, a);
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
    async fn a_late_hud_write_after_archive_is_dropped_and_promote_restores_recording() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let target = register_context(&d, Some("target"), Some(parent), principal);
        let c = crate::kj::test_helpers::confirmed_holder_caller(&d, parent);
        let result = d.dispatch(&[s("context"), s("archive"), s("target")], &c).await;
        assert!(result.is_ok(), "archive failed: {}", result.message());

        // A turn admitted before the archive finishes after it.
        d.kernel().hud().record_vibe(target, Some("🌊"));
        assert_eq!(d.kernel().hud().snapshot(target).vibe, None);

        let result = d.dispatch(&[s("context"), s("promote"), target.to_string()], &c).await;
        assert!(result.is_ok(), "promote failed: {}", result.message());
        assert_eq!(d.kernel().hud().snapshot(target).vibe, None, "promote inherits nothing");
        d.kernel().hud().record_vibe(target, Some("🔥"));
        assert_eq!(d.kernel().hud().snapshot(target).vibe.as_deref(), Some("🔥"));
    }

    #[tokio::test]
    async fn context_promote_then_reprompt_is_no_op() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("risingstar"), None, principal);
        let steward = register_context(&d, Some("steward"), None, principal);

        let c = performer_caller(&d, steward);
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
    async fn context_promote_slot_reports_displacement_and_rejects_invalid_digits() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let c = performer_caller(&d, register_context(&d, Some("steward"), None, principal));
        let first = register_context(&d, Some("first"), None, principal);
        register_context(&d, Some("second"), None, principal);
        let promote = |label: &str, slot: &str| [s("context"), s("promote"), s(label), s("--slot"), s(slot)];
        let result = d.dispatch(&promote("first", "7"), &c).await;
        assert!(result.is_ok() && result.message().contains("slot 7"), "{}", result.message());
        let invalid = d.dispatch(&promote("second", "10"), &c).await;
        assert!(!invalid.is_ok(), "{}", invalid.message());
        let result = d.dispatch(&promote("second", "7"), &c).await;
        assert!(result.is_ok() && result.message().contains(&first.short()), "{}", result.message());
        assert!(d.kernel_db().lock().get_context(first).unwrap().unwrap().promoted_at.is_none());
        let list = d.dispatch(&[s("context"), s("list")], &c).await;
        assert!(list.message().lines().any(|line| line.contains("second") && line.contains("[slot:7]")), "{}", list.message());
        let help = d.dispatch(&[s("context"), s("promote"), s("--help")], &c).await;
        assert!(help.message().contains("--slot <0-9>"), "{}", help.message());
    }

    #[tokio::test]
    async fn context_promote_slot_cannot_displace_a_protected_console() {
        let f = placement_fixture().await;
        let caller = placement_caller(f.bob_root, f.bob);
        let result = f.d.dispatch(&[s("context"), s("promote"), s("console"), s("--slot"), s("0")], &caller).await;
        assert!(result.is_ok(), "{}", result.message());
        let result = f.d.dispatch(&[s("context"), s("promote"), s("lane"), s("--slot"), s("0")], &caller).await;
        assert!(!result.is_ok() && result.message().contains("may demote it"), "{}", result.message());
        let prefix = format!("kj context promote: cannot displace {}: console is ", f.console.short());
        assert!(result.message().starts_with(&prefix), "{}", result.message());
        assert!(placement_row(&f, f.console).promoted_at.is_some());
        assert!(placement_unchanged(&placement_row(&f, f.lane)));
    }

    #[tokio::test]
    async fn context_demote_ladder_via_dispatch() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("falling"), None, principal);
        let steward = register_context(&d, Some("steward"), None, principal);
        let mut c = performer_caller(&d, steward);

        d.dispatch(&[s("context"), s("promote"), s("falling")], &c)
            .await;

        let mut membership = d.kernel().subscribe_context_membership();
        // promoted → unpromoted
        let result = d
            .dispatch(&[s("context"), s("demote"), s("falling")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("unpromoted"), "msg: {}", result.message());
        assert!(membership.has_changed().unwrap(), "unpromotion refreshes the roster");
        membership.borrow_and_update();

        // neither → demoted
        let result = d
            .dispatch(&[s("context"), s("demote"), s("falling")], &c)
            .await;
        assert!(result.is_ok());
        assert!(result.message().contains("demoted"), "msg: {}", result.message());

        assert!(membership.has_changed().unwrap(), "demotion refreshes the roster");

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
        let c = performer_caller(&d, ctx);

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

    /// The house as `kaijutsu-server bootstrap` builds it. ann (a root)
    /// plays her root console `ann` (her sheet's `root_ctx`); the console
    /// (her sheet's `console_ctx`) sits under it, played by the model
    /// character `rootbot`; banto plays the director seat `banto` under
    /// `ann`, and coder plays `lane` under banto's seat. bob (another root)
    /// plays his root console `bob`, and `elsewhere` is a worker in bob's
    /// lineage, played by `other`. The rules read the pointers and the
    /// performers. The root, console, and director
    /// seats hold Operator, as their rc grants it; the workers do not.
    struct PlacementFixture {
        d: std::sync::Arc<crate::kj::KjDispatcher>,
        ann: PrincipalId,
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
        let [ann, rootbot, banto, coder, bob, other] = std::array::from_fn(|_| PrincipalId::new());
        let root = register_context(&d, Some("ann"), None, ann);
        let console = register_context(&d, Some("console"), Some(root), ann);
        let seat = register_context(&d, Some("banto"), Some(root), ann);
        let lane = register_context(&d, Some("lane"), Some(seat), banto);
        let bob_root = register_context(&d, Some("bob"), None, bob);
        let elsewhere = register_context(&d, Some("elsewhere"), Some(bob_root), bob);
        let mut db = d.kernel_db().lock();
        for (principal_id, name, root) in [
            (ann, "placement-ann", true), (rootbot, "placement-rootbot", false), (banto, "placement-banto", false),
            (coder, "placement-coder", false), (bob, "placement-bob", true), (other, "placement-other", false),
        ] {
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some(if root { "person" } else { "actor" }.into()),
                created_at: 1,
                root,
                ..character_row(principal_id, s(name))
            }).unwrap();
        }
        for (context, performer) in [
            (root, ann), (console, rootbot), (seat, banto), (lane, coder), (bob_root, bob), (elsewhere, other),
        ] {
            db.update_performer(context, Some(performer)).unwrap();
        }
        db.set_character_root_ctx(ann, Some(root)).unwrap();
        db.set_character_root_ctx(bob, Some(bob_root)).unwrap();
        db.set_character_console_ctx(ann, Some(console)).unwrap();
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
        PlacementFixture { d, ann, rootbot, banto, coder, bob, root, console, seat, lane, bob_root, elsewhere }
    }

    fn placement_caller(context: ContextId, actor: PrincipalId) -> crate::kj::KjCaller {
        crate::kj::KjCaller::new(crate::invocation::Invocation::new(PrincipalId::new(), Some(context), kaijutsu_types::SessionId::new()).with_actor(actor, None))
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
        let ann = placement_caller(f.root, f.ann);
        for target in ["lane", "elsewhere", "banto", "console", "bob", "ann"] {
            for verb in ["promote", "demote", "demote"] {
                let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &ann).await;
                assert!(result.is_ok(), "a human root may {verb} {target}: {}", result.message());
            }
        }
        for target in ["lane", "banto", "console"] {
            let result = f.d.dispatch(&[s("context"), s("conclude"), s(target)], &ann).await;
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
        for (caller, who) in [(placement_caller(f.root, f.ann), "ann"), (placement_caller(f.console, f.rootbot), "console")] {
            let result = f.d.dispatch(&[s("context"), s("conclude"), s("ann")], &caller).await;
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
        let second = register_context(&f.d, Some("banto-2"), Some(f.root), f.ann);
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
    /// context, its supervisor's performer and its lineage root, or the console;
    /// its own context's refusal says to ask the console.
    #[tokio::test]
    async fn a_worker_without_operator_places_nothing() {
        let f = placement_fixture().await;
        let coder = placement_caller(f.lane, f.coder);
        for verb in ["promote", "demote", "conclude"] {
            let other = f.d.dispatch(&[s("context"), s(verb), s("elsewhere")], &coder).await;
            assert!(!other.is_ok(), "coder may not {verb} elsewhere: {}", other.message());
            assert!(other.message().contains("'operator'"), "the refusal names the capability: {}", other.message());
            assert!(other.message().contains("placement-banto, who performs this context's supervisor, or placement-ann, this context's lineage root, \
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
        for (target, id) in [("ann", f.root), ("console", f.console), ("bob", f.bob_root)] {
            for verb in ["promote", "demote", "conclude"] {
                let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &banto).await;
                assert!(!result.is_ok(), "the director may not {verb} {target}: {}", result.message());
                assert!(result.message().contains("console"), "{}", result.message());
            }
            assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
        }

        let console = placement_caller(f.console, f.rootbot);
        for (verb, target) in [("demote", "ann"), ("demote", "bob")] {
            let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &console).await;
            assert!(!result.is_ok(), "the console may not {verb} {target}: {}", result.message());
            assert!(result.message().contains("only a person"), "{}", result.message());
        }
        let result = f.d.dispatch(&[s("context"), s("demote"), s("console")], &console).await;
        assert!(!result.is_ok(), "the console may not demote itself: {}", result.message());
        assert!(result.message().contains("ann's console") && result.message().contains("only placement-ann"), "{}", result.message());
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

        let mut ann = placement_caller(f.lane, f.ann);
        for verb in ["promote", "demote", "demote"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("lane")], &ann).await;
            assert!(result.is_ok(), "ann may {verb} the lane from inside it: {}", result.message());
        }
        for (verb, target) in [("demote", "console"), ("conclude", "console"), ("demote", "banto")] {
            let result = f.d.dispatch(&[s("context"), s(verb), s(target)], &ann).await;
            assert!(result.is_ok(), "ann may {verb} {target} from the lane: {}", result.message());
        }
        let conclude = f.d.dispatch(&[s("context"), s("conclude"), s("ann")], &ann).await;
        assert!(!conclude.is_ok(), "nobody concludes a human root: {}", conclude.message());

        let latched = f.d.dispatch(&[s("context"), s("archive"), s("lane")], &ann).await;
        assert!(latched.is_latch(), "archive still needs --confirm: {latched:?}");
        ann.confirmed = true;
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("lane")], &ann).await;
        assert!(archived.is_ok(), "ann may archive the lane from inside it: {}", archived.message());
        assert!(placement_row(&f, f.lane).is_archived());
    }

    /// The narrow exception follows the live supervisor seat, not fork provenance
    /// or the actor alone. It does not grant authority over judge shadows.
    #[tokio::test]
    async fn a_supervisor_without_operator_archives_only_its_direct_actor() {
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
            db.set_context_supervisor(fork, Some(f.root)).unwrap();
        }
        let mut supervisor = placement_caller(f.seat, f.banto);
        let archive = |target: &str| vec![s("context"), s("archive"), s(target)];
        let result = f.d.dispatch(&archive("lane"), &supervisor).await;
        assert!(result.is_latch(), "archive still needs confirmation: {result:?}");
        supervisor.confirmed = true;
        for (target, id, caller) in [
            ("judge-lane", shadow, supervisor.clone()),
            ("provenance-only", fork, supervisor.clone()),
            ("lane", f.lane, crate::kj::KjCaller { inv: crate::invocation::Invocation { actor_id: f.coder, ..supervisor.inv.clone() }, ..supervisor.clone() }),
            ("lane", f.lane, crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: Some(f.elsewhere), ..supervisor.inv.clone() }, ..supervisor.clone() }),
        ] {
            let refused = f.d.dispatch(&archive(target), &caller).await;
            assert!(
                !refused.is_ok()
                    && (refused.message().contains("'operator'")
                        || refused.message().contains("denied")),
                "{target}: {refused:?}"
            );
            assert!(!placement_row(&f, id).is_archived());
        }
        let archived = f.d.dispatch(&archive("lane"), &supervisor).await;
        assert!(archived.is_ok(), "{}", archived.message());
        assert!(placement_row(&f, f.lane).is_archived());
    }

    /// A supervisor without `operator` creates only spawnable workers: actor,
    /// coder, and any rc directory whose `rc.toml` declares
    /// `[supervise] spawnable = true`.
    #[test]
    fn a_supervisor_without_operator_creates_only_spawnable_workers() {
        crate::on_rc_thread(a_supervisor_without_operator_creates_only_spawnable_workers_body);
    }

    async fn a_supervisor_without_operator_creates_only_spawnable_workers_body() {
        let f = placement_fixture().await;
        for (dir, rc_toml) in [
            ("researcher", "[supervise]\nspawnable = true\n"),
            ("unspawnable", "[supervise]\nspawnable = false\n"),
            ("bad-decl", "[supervise]\nspawnable = \"yes\"\n"),
        ] {
            crate::kj::test_helpers::install_rc_script_file(
                &f.d,
                &format!("/config/rc/{dir}/rc.toml"),
                rc_toml,
            ).await;
            crate::kj::test_helpers::install_rc_script_file(
                &f.d,
                &format!("/config/rc/{dir}/create/S00-noop.kai"),
                "true\n",
            ).await;
        }
        {
            let mut db = f.d.kernel_db().lock();
            for (name, dir) in [
                ("a-banto", "banto"),
                ("a-coder", "coder"),
                ("a-researcher", "researcher"),
                ("a-unspawnable", "unspawnable"),
                ("a-bad-decl", "bad-decl"),
            ] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some(dir.into()),
                    created_at: 1,
                    ..character_row(PrincipalId::new(), s(name))
                }).unwrap();
            }
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Supervise);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let supervisor = placement_caller(f.lane, f.coder);

        let refused = f.d.dispatch(&[s("context"), s("create"), s("a-banto"), s("--name"), s("boss")], &supervisor).await;
        assert!(!refused.is_ok(), "a senpai must not create a non-spawnable banto: {refused:?}");
        assert!(refused.message().contains("not spawnable"), "{}", refused.message());
        assert!(f.d.kernel_db().lock().find_context_by_label("boss").unwrap().is_none());

        let disabled = f.d.dispatch(&[s("context"), s("create"), s("a-unspawnable"), s("--name"), s("off")], &supervisor).await;
        assert!(!disabled.is_ok() && disabled.message().contains("not spawnable"), "{}", disabled.message());

        let malformed = f.d.dispatch(&[s("context"), s("create"), s("a-bad-decl"), s("--name"), s("bad")], &supervisor).await;
        assert!(!malformed.is_ok(), "{malformed:?}");
        assert!(
            malformed.message().contains("/config/rc/bad-decl/rc.toml")
                && malformed.message().contains("supervise.spawnable"),
            "a malformed declaration fails closed naming file and key: {}",
            malformed.message()
        );

        let remote = f.d.dispatch(&[s("context"), s("create"), s("placement-coder"), s("--execution"), s("key"), s("--workspace"), s("repo")], &supervisor).await;
        assert!(!remote.is_ok() && remote.message().contains("operator"), "{}", remote.message());

        for (character, label) in [
            ("placement-coder", "lane2"),
            ("a-coder", "coder-lane"),
            ("a-researcher", "research-lane"),
        ] {
            let made = f.d.dispatch(&[s("context"), s("create"), s(character), s("--name"), s(label)], &supervisor).await;
            assert!(made.is_ok(), "a senpai creates spawnable {character}: {}", made.message());
            assert!(f.d.kernel_db().lock().find_context_by_label(label).unwrap().is_some());
        }
    }

    /// The rule yields the create path's own errors first: an unknown
    /// character and a character with no rc directory are not "not actor".
    #[tokio::test]
    async fn a_supervisor_create_keeps_the_actionable_errors() {
        let f = placement_fixture().await;
        {
            let mut db = f.d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                created_at: 1,
                ..character_row(PrincipalId::new(), s("no-rc"))
            }).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Supervise);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let supervisor = placement_caller(f.lane, f.coder);
        let missing = f.d.dispatch(&[s("context"), s("create"), s("ghost")], &supervisor).await;
        assert!(missing.message().contains("no character named"), "{}", missing.message());
        let no_rc = f.d.dispatch(&[s("context"), s("create"), s("no-rc")], &supervisor).await;
        assert!(no_rc.message().contains("no rc directory"), "{}", no_rc.message());
    }

    /// A live root character acting from a supervisor seat keeps full create reach.
    #[tokio::test]
    async fn a_live_root_from_a_supervisor_seat_creates_any_character() {
        let f = placement_fixture().await;
        {
            let mut db = f.d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("banto".into()),
                created_at: 1,
                ..character_row(PrincipalId::new(), s("a-banto"))
            }).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Supervise);
            db.upsert_context_binding(f.lane, &binding).unwrap();
        }
        let ann = placement_caller(f.lane, f.ann);
        let result = f.d.dispatch(&[s("context"), s("create"), s("a-banto"), s("--name"), s("boss")], &ann).await;
        assert!(!result.message().contains("not spawnable"), "{}", result.message());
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

        let ann = placement_caller(f.lane, f.ann);
        let rotated = f.d.dispatch(&[s("context"), s("rotate"), s("lane")], &ann).await;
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
        f.d.kernel_db().lock().retire_character(f.ann, 2).unwrap();
        let ann = placement_caller(f.lane, f.ann);
        let result = f.d.dispatch(&[s("context"), s("demote"), s("elsewhere")], &ann).await;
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
            assert!(!result.is_ok(), "banto may not {verb} {target} from ann's root console: {}", result.message());
        }
        for id in [f.console, f.bob_root] {
            assert!(placement_unchanged(&placement_row(&f, id)), "a refusal changes nothing");
        }
    }

    /// Console authority comes from the sheet pointer, not the `console-2` label.
    #[tokio::test]
    async fn a_console_labeled_context_no_sheet_names_is_not_the_console() {
        let f = placement_fixture().await;
        let other = register_context(&f.d, Some("console-2"), Some(f.root), f.ann);
        {
            let db = f.d.kernel_db().lock();
            db.update_performer(other, Some(f.rootbot)).unwrap();
        }
        let impostor = placement_caller(other, f.rootbot);
        let result = f.d.dispatch(&[s("context"), s("promote"), s("ann")], &impostor).await;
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
            assert!(!result.is_ok(), "bob may not {verb} ann's console: {}", result.message());
            assert!(result.message().contains("only placement-ann"), "{}", result.message());
        }
        let mut rootbot = placement_caller(f.console, f.rootbot);
        rootbot.confirmed = true;
        let result = f.d.dispatch(&[s("context"), s("archive"), s("console")], &rootbot).await;
        assert!(!result.is_ok(), "the console's performer may not archive it: {}", result.message());
        assert!(placement_unchanged(&placement_row(&f, f.console)), "a refusal changes nothing");

        let promoted = f.d.dispatch(&[s("context"), s("promote"), s("console")], &bob).await;
        assert!(promoted.is_ok(), "another person may still promote the console: {}", promoted.message());

        let mut ann = placement_caller(f.lane, f.ann);
        ann.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &ann).await;
            assert!(result.is_ok(), "ann may {verb} her console from a lane: {}", result.message());
        }
        assert!(placement_row(&f, f.console).is_archived());
        assert_eq!(f.d.kernel_db().lock().get_character(f.ann).unwrap().unwrap().console_ctx, None, "the archive cleared the pointer");
    }

    /// Demoting past the rim into archive still refuses root consoles.
    #[tokio::test]
    async fn the_demote_step_that_archives_refuses_a_root_console() {
        let f = placement_fixture().await;
        let ann = placement_caller(f.lane, f.ann);
        let mut confirmed = ann.clone();
        confirmed.confirmed = true;
        for (target, id) in [("ann", f.root), ("bob", f.bob_root)] {
            let demoted = f.d.dispatch(&[s("context"), s("demote"), s(target)], &ann).await;
            assert!(demoted.is_ok() && demoted.message().contains("demoted"), "{}", demoted.message());
            for caller in [&ann, &confirmed] {
                let refused = f.d.dispatch(&[s("context"), s("demote"), s(target)], caller).await;
                assert!(matches!(refused, KjResult::Err(_)), "demote must not archive root console {target}: {refused:?}");
                assert!(
                    refused.message().contains(&format!("{target} is a root console"))
                        && refused.message().contains(&format!("kj context rotate '{target}'")),
                    "the refusal is archive's: {}", refused.message()
                );
                assert!(!placement_row(&f, id).is_archived(), "{target} stays live");
            }
        }
        let db = f.d.kernel_db().lock();
        assert_eq!(db.get_character(f.ann).unwrap().unwrap().root_ctx, Some(f.root));
        assert_eq!(db.get_character(f.bob).unwrap().unwrap().root_ctx, Some(f.bob_root));
    }

    /// Retiring a person clears their sheet pointers so another person can
    /// archive their former console.
    #[tokio::test]
    async fn another_person_archives_the_console_of_a_retired_person() {
        let f = placement_fixture().await;
        let hub = f.d.ensure_mcp_hub(f.ann).unwrap();
        // Only a live person retires a person.
        let mut retire = test_caller();
        retire.inv.actor_id = f.bob;
        retire.confirmed = true;
        let retired = f.d.dispatch(&[s("character"), s("retire"), s("placement-ann")], &retire).await;
        assert!(retired.is_ok(), "{}", retired.message());
        let sheet = f.d.kernel_db().lock().get_character(f.ann).unwrap().unwrap();
        assert_eq!((sheet.console_ctx, sheet.mcp_hub_ctx, sheet.root_ctx), (None, None, None), "retirement clears the pointers");
        assert!(!placement_row(&f, f.console).is_archived(), "banto performs the console, so retirement leaves it");
        assert!(!placement_row(&f, hub).is_archived(), "the hub has no performer, so retirement leaves it");

        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("console")], &bob).await;
        assert!(archived.is_ok(), "another person archives the former console: {}", archived.message());
        assert!(placement_row(&f, f.console).is_archived());
    }

    /// A supervisor cycle refuses and names the cycle rather than treating it as
    /// having no live root.
    #[tokio::test]
    async fn a_person_does_not_archive_a_context_in_a_supervisor_cycle() {
        let f = placement_fixture().await;
        let [x, y] = ["loop-x", "loop-y"].map(|label| register_context(&f.d, Some(label), Some(f.elsewhere), f.bob));
        {
            let mut db = f.d.kernel_db().lock();
            for context in [x, y] {
                db.update_performer(context, Some(f.coder)).unwrap();
            }
            let conn = db.conn_for_test_mut();
            for (context, supervisor) in [(x, y), (y, x)] {
                conn.execute(
                    "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                    rusqlite::params![supervisor.as_bytes().to_vec(), context.as_bytes().to_vec()],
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
            db.retire_character(f.ann, 2).unwrap();
            db.set_character_console_ctx(f.ann, Some(f.console)).unwrap();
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
        let mut ann = placement_caller(f.lane, f.ann);
        ann.confirmed = true;
        for verb in ["demote", "conclude", "archive"] {
            let result = f.d.dispatch(&[s("context"), s(verb), s("console")], &ann).await;
            assert!(!result.is_ok(), "two owners refuse {verb}: {}", result.message());
            assert!(
                result.message().contains("placement-ann") && result.message().contains("placement-bob"),
                "the refusal names both sheets: {}", result.message()
            );
        }
        assert!(placement_unchanged(&placement_row(&f, f.console)));
    }

    /// An MCP hub cannot be archived while live sessions have it as their parent.
    #[tokio::test]
    async fn an_mcp_hub_with_live_sessions_is_not_archived() {
        let f = placement_fixture().await;
        let hub = f.d.ensure_mcp_hub(f.ann).unwrap();
        let session = register_context(&f.d, Some("mcp-session"), Some(hub), f.ann);
        f.d.kernel_db().lock().update_performer(session, Some(f.coder)).unwrap();
        let mut ann = placement_caller(f.root, f.ann);
        ann.confirmed = true;
        for verb in ["archive", "demote"] {
            if verb == "demote" {
                let demoted = f.d.dispatch(&[s("context"), s("demote"), s("mcp/placement-ann")], &ann).await;
                assert!(demoted.is_ok(), "{}", demoted.message());
            }
            let refused = f.d.dispatch(&[s("context"), s(verb), s("mcp/placement-ann")], &ann).await;
            assert!(matches!(refused, KjResult::Err(_)), "{verb} must not archive a hub with live sessions: {refused:?}");
            assert!(refused.message().contains("mcp-session"), "the refusal names the session: {}", refused.message());
            assert!(!placement_row(&f, hub).is_archived());
        }

        let ended = f.d.dispatch(&[s("context"), s("archive"), s("mcp-session")], &ann).await;
        assert!(ended.is_ok(), "{}", ended.message());
        let archived = f.d.dispatch(&[s("context"), s("archive"), s("mcp/placement-ann")], &ann).await;
        assert!(archived.is_ok(), "a hub with no live session archives: {}", archived.message());
        assert_eq!(f.d.kernel_db().lock().get_character(f.ann).unwrap().unwrap().mcp_hub_ctx, None);
    }

    /// The demote step that archives a context latches like
    /// `kj context archive`: without `--confirm` nothing changes and no
    /// archive lifecycle runs; with it the context is archived. The latch
    /// holds for a privileged caller too.
    /// Whether `ctx` has a recorded run of the `archive` rc lifecycle.
    pub(crate) fn archive_lifecycle_ran(d: &crate::kj::KjDispatcher, ctx: ContextId) -> bool {
        let db = d.kernel_db().lock();
        approval_ledger::rc_runs::list_runs(db.conn_for_ledger())
            .unwrap()
            .into_iter()
            .any(|r| r.context_id == ctx.as_bytes().to_vec() && r.verb == crate::rc::VERB_ARCHIVE)
    }

    /// Install an `archive` script in the rc directory of `ctx`'s performer.
    pub(crate) async fn install_archive_script(d: &crate::kj::KjDispatcher, ctx: ContextId, body: &str) {
        let dir = {
            let db = d.kernel_db().lock();
            let performer = db.get_context(ctx).unwrap().unwrap().performer.expect("an archive script runs for a performed context");
            db.get_character(performer).unwrap().unwrap().rc_dir.expect("the performer names an rc directory")
        };
        install_rc_script_file(d, &format!("/config/rc/{dir}/archive/S10-test.kai"), body).await;
    }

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
        let ann = placement_caller(f.lane, f.ann);
        let demoted = f.d.dispatch(&[s("context"), s("demote"), s("console")], &ann).await;
        assert!(demoted.is_ok() && demoted.message().contains("demoted"), "{}", demoted.message());

        let mut bob = placement_caller(f.bob_root, f.bob);
        bob.confirmed = true;
        let refused = f.d.dispatch(&[s("context"), s("demote"), s("console")], &bob).await;
        let KjResult::Err(message) = refused else { panic!("expected a refusal, got {refused:?}") };
        assert!(message.contains("only placement-ann"), "{message}");
        assert!(!archive_lifecycle_ran(&f.d, f.console), "the refusal ran no archive lifecycle");
        assert!(!placement_row(&f, f.console).is_archived());
    }

    #[tokio::test]
    async fn context_promote_surfaces_the_ring_full_error() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let c = performer_caller(&d, register_context(&d, Some("steward"), None, principal));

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

        let c = performer_caller(&d, ctx);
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
        let c = performer_caller(&d, ctx);
        for path in ["/scratch/missing", "/scratch/file", "scratch/work"] {
            let result = d.dispatch(&[s("context"), s("set"), s("."), s("--cwd"), s(path)], &c).await;
            assert!(!result.is_ok(), "set --cwd {path} must refuse: {}", result.message());
            assert!(result.message().contains(path), "the refusal names {path}: {}", result.message());
        }
        assert!(d.kernel_db().lock().get_context_shell(ctx).unwrap().is_none(), "a refused cwd writes nothing");
    }

    async fn project_create_fixture() -> (std::sync::Arc<crate::kj::KjDispatcher>, crate::kj::KjCaller) {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel_db().lock().set_authority(std::sync::Arc::new(
            crate::authority::AuthorityService::from_mounts(d.kernel().vfs().clone()),
        ));
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel().register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await.unwrap();
        let lead = PrincipalId::new();
        let root = root_character(&d);
        let console = register_context(&d, Some("owner"), None, root);
        let seat = register_context(&d, Some("lead"), Some(console), lead);
        {
            let db = d.kernel_db().lock();
            db.assign_test_review(console, Some(root), None).unwrap();
            db.insert_character(&character_row(lead, "supervisor")).unwrap();
            db.write_context_character(seat, lead, Some(console), None).unwrap();
        }
        let caller = performer_caller(&d, seat);
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Supervise);
        {
            let mut db = d.kernel_db().lock();
            db.upsert_context_binding(seat, &binding).unwrap();
            let root = db.lineage_root(seat).unwrap();
            let worker = seed_test_performer(&db);
            let sql = db.conn_for_test_mut();
            sql.execute_batch(r#"
                INSERT INTO workspaces (workspace_id, label, created_by) VALUES (randomblob(16), 'demo', randomblob(16));
                INSERT INTO workspace_projects (workspace_id, revision, defaults_json)
                SELECT workspace_id, 1, '{"MODE":"original","CHANNEL":"stable"}' FROM workspaces WHERE label = 'demo';
            "#).unwrap();
            for performer in [lead, worker] {
                sql.execute(
                    "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
                     SELECT workspace_id, ?1, ?2, 0, randomblob(16) FROM workspace_projects",
                    rusqlite::params![root.as_bytes().as_slice(), performer.as_bytes().as_slice()],
                ).unwrap();
            }
            sql.execute(
                "INSERT INTO workspace_project_place (workspace_id, lineage_root, placer, worker)
                 SELECT workspace_id, ?1, ?2, ?3 FROM workspace_projects",
                rusqlite::params![root.as_bytes().as_slice(), lead.as_bytes().as_slice(), worker.as_bytes().as_slice()],
            ).unwrap();
        }
        (d, caller)
    }

    #[tokio::test]
    async fn project_create_help_distinguishes_project_from_operator_export() {
        let d = test_dispatcher().await;
        let help = d.dispatch(&argv(&["context", "create", "--help"]), &test_caller()).await;
        let text = help.message().to_ascii_lowercase();
        assert!(help.is_ok() && text.contains("project") && text.contains("export") && text.contains("operator"), "{text}");
    }

    #[test]
    fn project_create_uses_the_callers_grant_but_not_its_local_directory() {
        crate::on_rc_thread(|| async {
            let (d, caller) = project_create_fixture().await;
            let lead = caller.inv.context_id.unwrap();
            set_cwd(&d, lead, "/work/missing");
            let args = argv(&["context", "create", TEST_PERFORMER, "--workspace", "demo", "--env", "MODE=explicit"]);
            let result = d.dispatch(&args, &caller).await;
            assert!(result.is_ok(), "{result:?}");
            let id = d.kernel_db().lock().resolve_context(TEST_PERFORMER).unwrap();
            assert!(d.kernel().admit_context(id).is_ok());
            let db = d.kernel_db().lock();
            assert_eq!(db.supervisor_of(id).unwrap(), Some(lead));
            assert_eq!(db.project_access(id).unwrap().unwrap().operations, 0);
            assert!(db.get_context_shell(id).unwrap().and_then(|s| s.cwd).is_none());
            assert!(db.execution_binding(id).unwrap().is_none());
            assert!(db.require_local_execution(id).is_err());
            let env = db.get_context_exports(id).unwrap();
            assert!(env.iter().any(|v| v.key == "MODE" && v.value == "explicit"));
            assert!(env.iter().any(|v| v.key == "CHANNEL" && v.value == "stable"));
            assert!(!db.get_context_binding(id).unwrap().unwrap().has_authority("operator"));
        });
    }

    #[test]
    fn project_create_refuses_bad_overrides_and_indirect_placement_before_insert() {
        crate::on_rc_thread(|| async {
            let (d, caller) = project_create_fixture().await;
            let count = || d.kernel_db().lock().list_all_contexts().unwrap().len();
            let before = count();
            for (flag, value) in [("--env", "HOME=/work/host"), ("--env", "KJ_TURN=test"),
                ("--env", "SSH_AUTH_SOCK=/work/socket"), ("--cwd", "/work"), ("--supervisor", "owner")] {
                let result = d.dispatch(&argv(&["context", "create", TEST_PERFORMER, "--workspace", "demo", flag, value]), &caller).await;
                let expected = if flag == "--env" { value.split('=').next().unwrap() } else { flag };
                assert!(!result.is_ok() && result.message().contains(expected), "{flag} {value}: {result:?}");
                assert_eq!(count(), before);
            }
            d.kernel_db().lock().conn_for_test_mut().execute("DELETE FROM workspace_project_place", []).unwrap();
            let mut errors = Vec::new();
            for label in ["demo", "unknown"] {
                let result = d.dispatch(&argv(&["context", "create", TEST_PERFORMER, "--workspace", label]), &caller).await;
                assert!(!result.is_ok() && result.message().contains("project"), "{result:?}");
                errors.push(result.message().replace(label, "<label>"));
                assert_eq!(count(), before);
            }
            assert_eq!(errors[0], errors[1]);
        });
    }

    #[test]
    fn project_create_rechecks_placement_after_a_successful_lifecycle() {
        crate::on_rc_thread(|| async {
            let (d, caller) = project_create_fixture().await;
            d.kernel_db().lock().conn_for_test_mut().execute_batch(
                "CREATE TEMP TRIGGER revoke_at_startup AFTER UPDATE OF finished_at ON rc_runs
                 WHEN NEW.verb = 'create' AND NEW.finished_at IS NOT NULL AND NEW.outcome = 'ok'
                  AND EXISTS (SELECT 1 FROM context_project WHERE context_id = NEW.context_id AND pending_create = 1)
                 BEGIN DELETE FROM workspace_project_place; END;",
            ).unwrap();
            let result = d.dispatch(&argv(&["context", "create", TEST_PERFORMER, "--workspace", "demo"]), &caller).await;
            assert!(!result.is_ok() && result.message().contains("placement changed"), "{result:?}");
            let child = d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
                .find(|r| r.label.as_deref() == Some(TEST_PERFORMER)).unwrap();
            assert!(child.is_archived());
            assert!(d.kernel().admit_context(child.context_id).is_err());
        });
    }

    #[test]
    fn project_create_interrupted_during_rc_keeps_the_worker_inert() {
        crate::on_rc_thread(|| async {
            use std::time::Duration;
            for drop_request in [false, true] {
                let (d, caller) = project_create_fixture().await;
                install_rc_script_file(&d, "/config/rc/actor/create/S99-hold.kai",
                    "kj block create --role system --kind notification --content startup-marker; sleep 10").await;
                let args = argv(&["context", "create", TEST_PERFORMER, "--workspace", "demo"]);
                let mut create = Box::pin(d.dispatch(&args, &caller));
                let id = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut inspect = tokio::time::interval(Duration::from_millis(5));
                    loop {
                        tokio::select! {
                            result = &mut create => panic!("create returned before interruption: {result:?}"),
                            _ = inspect.tick() => {
                                let child = d.kernel_db().lock().find_context_by_label(TEST_PERFORMER).unwrap();
                                if let Some(row) = child
                                    && d.block_store().block_snapshots(row.context_id).unwrap_or_default().iter()
                                        .any(|block| block.content == "startup-marker")
                                {
                                    break row.context_id;
                                }
                            }
                        }
                    }
                }).await.expect("the last create script reached its marker");
                assert!(d.kernel().admit_context(id).is_err(), "the worker cannot run while create is pending");
                assert!(d.kernel_db().lock().project_access(id).is_err());
                if drop_request {
                    drop(create);
                } else {
                    caller.cancel.cancel();
                    let result = tokio::time::timeout(Duration::from_secs(2), create).await.expect("create stopped");
                    assert!(!result.is_ok() && result.message().contains("cancel"), "{result:?}");
                }
                assert!(d.kernel_db().lock().get_context(id).unwrap().unwrap().is_archived());
                assert!(d.kernel_db().lock().promote_context(id).is_err());
                assert!(d.kernel().admit_context(id).is_err());
                assert!(d.kernel_db().lock().project_access(id).is_err());
            }
        });
    }

    #[test]
    fn project_create_never_activates_failed_or_cancelled_workers() {
        crate::on_rc_thread(|| async {
            for cancelled in [false, true] {
                let (d, caller) = project_create_fixture().await;
                if cancelled {
                    caller.cancel.cancel();
                } else {
                    install_rc_script_file(&d, "/config/rc/actor/create/S99-fail.kai", "exit 1\n").await;
                }
                let result = d.dispatch(&argv(&["context", "create", TEST_PERFORMER, "--workspace", "demo"]), &caller).await;
                assert!(!result.is_ok() && result.message().contains(if cancelled { "cancel" } else { "lifecycle" }), "{result:?}");
                let child = d.kernel_db().lock().list_all_contexts().unwrap().into_iter().find(|r| r.label.as_deref() == Some(TEST_PERFORMER));
                if cancelled && child.is_none() { continue; }
                let child = child.expect("preserve failed rc diagnostics");
                assert!(child.is_archived(), "{child:?}");
                assert!(d.kernel().admit_context(child.context_id).is_err());
                assert!(d.kernel_db().lock().project_access(child.context_id).is_err());
                // Promoting an archived diagnostic must not finish an interrupted create.
                assert!(d.kernel_db().lock().promote_context(child.context_id).is_err());
                assert!(d.kernel().admit_context(child.context_id).is_err());
                assert!(d.kernel_db().lock().project_access(child.context_id).is_err());
            }
        });
    }

    #[test]
    fn kaishd_create_pins_execution_without_inheriting_a_local_cwd() {
        crate::on_rc_thread(kaishd_create_body);
    }

    async fn kaishd_create_body() {
        let d = wired_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        let c = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &c);
        set_cwd(&d, parent, "/work/missing");
        let (info, jobs) = d.kernel().execution().register(s("key"), kaijutsu_types::kaishd::Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: s("key"),
            workspace: s("repo"),
            workspace_root: s("/work/repo"),
            generation: s("one"),
            boot_id: [1u8; 16],
            conn_seq: 1,
            profile: kaijutsu_types::kaishd::Profile::ReadOnly,
            max_concurrent_ops: 4,
            confinement_backend: s("none"),
            label: None,
        }).await.unwrap();
        let binding = info.binding;
        let args = [s("context"), s("create"), s("kohai-tester"), s("--name"), s("remote"),
            s("--execution"), s("key"), s("--workspace"), s("repo")];
        assert!(!d.dispatch(&args[..7], &c).await.is_ok());
        let result = d.dispatch(&args, &c).await;
        assert!(result.is_ok(), "{}", result.message());
        let id = d.kernel_db().lock().resolve_context("remote").unwrap();
        {
            let db = d.kernel_db().lock();
            assert!(db.insert_execution_binding(id, &binding).is_err());
            assert_eq!(db.execution_binding(id).unwrap().as_ref(), Some(&binding));
            assert!(db.get_context_shell(id).unwrap().and_then(|s| s.cwd).is_none());
        }
        drop(jobs);
        let info = d.dispatch(&[s("context"), s("info"), s("remote")], &c).await;
        assert!(info.message().contains("Execution: key workspace: repo (unavailable)"), "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = info else { panic!("missing context info") };
        assert_eq!(data["execution"], serde_json::json!(binding));
        assert_eq!(data["execution_available"], false);
        let result = d.dispatch(&[s("context"), s("set"), s("remote"), s("--cwd"), s("/work/missing")], &c).await;
        assert!(result.message().contains("remote execution provider"), "{}", result.message());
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
             set its work tree with `kj context set '{short}' --cwd DIR`", short = ctx.short()));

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

        let c = performer_caller(&d, ctx);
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
        let c = performer_caller(&d, ctx);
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

        let c = performer_caller(&d, ctx);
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

        let c = performer_caller(&d, ctx);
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

        let c = performer_caller(&d, ctx);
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

    /// An environment section that cannot be read is an error, not an empty one.
    #[tokio::test]
    async fn context_info_refuses_an_environment_it_cannot_read() {
        for damage in [
            "ALTER TABLE context_env RENAME TO gone",
            "ALTER TABLE context_shell RENAME TO gone",
            "ALTER TABLE workspace_paths RENAME TO gone",
            "UPDATE workspaces SET label = x'ff'",
        ] {
            let d = test_dispatcher().await;
            let ctx = register_context(&d, Some("damaged"), None, PrincipalId::new());
            {
                let db = d.kernel_db().lock();
                let workspace = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
                db.update_workspace(ctx, Some(workspace)).unwrap();
                db.conn_for_ledger().execute_batch(damage).unwrap();
            }
            let result = d.dispatch(&[s("context"), s("info")], &caller_with_context(ctx)).await;
            assert!(!result.is_ok(), "{damage}: {}", result.message());
        }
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
                cwd: Some("/home/player/kaijutsu".into()),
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
                    Some("/home/player/kaijutsu"),
                    "data.cwd must carry the configured path, not null: {v:?}"
                );
                assert!(
                    msg.contains("Cwd:     /home/player/kaijutsu"),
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
                assert!(line.contains("has no model: ") && line.contains("`kj character model set 'model-"), "{line}");
                assert!(line.contains("'<backend>/<model>'`, then `kj context rotate`"), "{line}");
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
        d.block_store().create_document(early, crate::DocKind::Conversation, None).unwrap();
        d.block_store()
            .insert_block(
                early, None, None, kaijutsu_types::Role::User, kaijutsu_types::BlockKind::Text, "material",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            )
            .unwrap();
        d.kernel_db().lock().seed_test_slots(principal, "mock", "mock-model", &["model"]).unwrap();

        let result = d.dispatch(&[s("context"), s("info")], &performer_caller(&d, early)).await;
        let KjResult::Ok { data: Some(v), .. } = &result else { panic!("{result:?}") };
        let line = v["model_absent"].as_str().expect("a reason");
        assert!(line.contains("early-ctx") && line.contains("made before"), "{line}");
        assert!(line.contains("`kj context rotate 'early-ctx'`"), "{line}");
        assert!(!line.contains("kj character model set"), "the character has a model: {line}");

        let fork = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &performer_caller(&d, early)).await;
        assert!(!fork.is_ok(), "{}", fork.message());
        let msg = fork.message();
        assert!(msg.contains("cannot distill") && msg.contains("made before"), "{msg}");
        assert!(msg.contains("`kj context rotate 'early-ctx'`") && !msg.contains("kj character model set"), "{msg}");
    }

    /// A `distill` slot on a council server without `max_tokens` refuses
    /// distillation before sending a request.
    #[tokio::test]
    async fn a_distill_slot_on_a_council_server_with_no_max_tokens_refuses_naming_the_fix() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_model(&d, Some("council-distill"), None, principal, &[]);
        d.block_store().create_document(source, crate::DocKind::Conversation, None).unwrap();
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
        let fork = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &performer_caller(&d, source)).await;
        assert!(!fork.is_ok(), "{}", fork.message());
        let msg = fork.message();
        assert!(msg.contains("cannot distill") && msg.contains("has no max_tokens"), "{msg}");
        assert!(msg.contains(&format!("`kj character slot set '{name}' 'distill' 'nagaya/gemma' --max-tokens '<n>'`")), "{msg}");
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
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(character, format!("windowed-{label}"))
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
        // Each change of a character's model is one a person allowed.
        let r = d.dispatch_allowed(&set("claude-opus-5"), &c, true).await;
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

        let r = d.dispatch_allowed(&set("claude-haiku-4-5"), &c, true).await;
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
        let ann = test_reviewer_principal();
        d.kernel_db().lock().set_character_mcp_hub_ctx(ann, Some(hub)).unwrap();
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
                "has no model: kohai-tester has no model; `kj character model set 'kohai-tester' '<backend>/<model>'`, then `kj context rotate`"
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
        // The actor rc adds no coding env beside it.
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
        for (principal_id, name, root) in [(solo, "solo", true), (coder, "actor", false)] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some(if root { "person" } else { name }.into()),
                root,
                ..character_row(principal_id, name)
            }).unwrap();
        }
        let root = register_context(&d, Some("solo"), None, solo);
        d.kernel_db().lock().assign_test_review(root, Some(solo), None).unwrap();
        install_rc_script_file(
            &d,
            "/config/rc/actor/create/S50-egress.kai",
            "set -e\nkj context set . --egress-allow '*'\n",
        )
        .await;

        let solo_call = crate::kj::KjCaller::new(crate::invocation::Invocation::new(solo, Some(root), kaijutsu_types::SessionId::new()));
        let created = d
            .dispatch(&[s("context"), s("create"), s("actor"), s("--name"), s("bench")], &solo_call)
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
        let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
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

    /// The banto stance names its supervisor from `kj context info` and points
    /// reports at `kj drift push .supervisor`.
    #[test]
    fn banto_stance_names_its_supervisor_from_the_kernel_fact() {
        crate::on_rc_thread(banto_stance_names_its_supervisor_from_the_kernel_fact_body);
    }

    async fn banto_stance_names_its_supervisor_from_the_kernel_fact_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("senpai-seat"), None, principal);
        let create_caller = caller_with_context(parent);
        let banto = PrincipalId::new();
        for (principal_id, name, dir) in [(create_caller.inv.actor_id, "sensei", "actor"), (banto, "banto", "banto")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some(dir.into()),
                ..character_row(principal_id, s(name))
            }).unwrap();
        }
        d.kernel_db().lock().update_performer(parent, Some(create_caller.inv.actor_id)).unwrap();
        let create = d
            .dispatch(&[s("context"), s("create"), s("banto"), s("--name"), s("banto-seat")], &create_caller)
            .await;
        assert!(create.is_ok(), "create failed: {}", create.message());
        let ctx = d.kernel_db().lock().resolve_context("banto-seat").expect("banto-seat exists");
        let result = d.dispatch(&[s("context"), s("prompt"), ctx.to_hex()], &caller_with_context(ctx)).await;
        assert!(result.is_ok(), "prompt failed: {}", result.message());
        let flat = result.message().split_whitespace().collect::<Vec<_>>().join(" ");
        // The stance sends reports up through `.supervisor`; the turn-start
        // `<situation>` it points to names the supervisor (context_info tests).
        for said in [
            "You steward active work and watch queues that need attention.",
            "plain text reply and no tool call",
            "`ERR` means that check failed",
            "`<situation>` records your context, performer, model, and supervisor at turn start.",
            "kj drift push .supervisor",
        ] {
            assert!(flat.contains(said), "banto stance is missing {said:?}: {flat}");
        }
    }

    #[tokio::test]
    async fn system_prompt_read_failure_reaches_preview() {
        let d = test_dispatcher().await;
        let context_id = register_context(&d, Some("missing-document"), None, PrincipalId::new());
        {
            let db = d.kernel_db().lock();
            let conn = db.conn_for_ledger();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute("DELETE FROM documents WHERE document_id = ?1", [context_id.as_bytes().as_slice()]).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        }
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

        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(create_caller.inv.actor_id, s("ann"))
        }).unwrap();
        d.kernel_db().lock().assign_stand_in_character(parent, create_caller.inv.actor_id).unwrap();

        let create = d
            .dispatch(
                &[s("context"), s("create"), s(&rc_performer(&d, "actor")), s("--name"), s("c1")],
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

        let coder_stance = crate::seed_scripts::seed_body("/config/rc/actor/create/S00-stance.md")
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
                &[s("context"), s("create"), s(&rc_performer(&d, "actor")), s("--name"), s("before")],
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
        let coder_stance = crate::seed_scripts::seed_body("/config/rc/actor/create/S00-stance.md")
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
                std::path::Path::new("/config/rc/actor/create/S00-stance.md"),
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
                &[s("context"), s("create"), s(&rc_performer(&d, "actor")), s("--name"), s("after")],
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

    /// `<situation>` names the context's instance and supervisor beside its
    /// performer (root consoles have no supervisor, so no element).
    #[tokio::test]
    async fn context_prompt_situation_names_the_supervisor() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let root = register_root_context(&d);
        let banto = PrincipalId::new();
        let coder = PrincipalId::new();
        for (principal_id, name) in [(banto, "banto"), (coder, "coder")] {
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(principal_id, name)
            }).unwrap();
        }
        let seat = register_context(&d, Some("banto-seat"), Some(root), ann);
        let lane = register_context(&d, Some("lane"), Some(seat), ann);
        for (ctx, who) in [(seat, banto), (lane, coder)] {
            d.kernel_db().lock().update_performer(ctx, Some(who)).unwrap();
        }
        for ctx in [root, seat, lane] {
            let _ = d.block_store().create_document(ctx, crate::DocKind::Conversation, None);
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
            lane_situation.contains(&format!("<supervisor id=\"{}\" context=\"banto-seat\" character=\"banto\"/>", seat.short())),
            "{lane_situation}"
        );
        assert!(lane_situation.contains("name=\"coder\""), "the performer stays beside it: {lane_situation}");
        assert!(!lane_situation.contains("<reviewer"), "{lane_situation}");
        let seat_situation = situation(seat).await;
        assert!(
            seat_situation.contains(&format!("<supervisor id=\"{}\" context=\"ann\" character=\"ann\"/>", root.short())),
            "{seat_situation}"
        );
        let root_situation = situation(root).await;
        assert!(!root_situation.contains("<supervisor"), "a root console has no supervisor: {root_situation}");
        assert!(root_situation.contains(&format!("<performer id=\"{ann}\" name=\"ann\"/>")), "{root_situation}");

        // The edge is the context character's: moving it changes the fact.
        d.kernel_db().lock().set_context_supervisor(lane, Some(root)).unwrap();
        let moved = situation(lane).await;
        assert!(
            moved.contains(&format!("<supervisor id=\"{}\" context=\"ann\" character=\"ann\"/>", root.short())),
            "{moved}"
        );
    }

    /// `kj context info` names the context's supervisor and its character; a
    /// context with no performer shows neither.
    #[tokio::test]
    async fn context_info_shows_the_supervisor_of_a_context_character() {
        let d = test_dispatcher().await;
        let ann = test_reviewer_principal();
        let root = register_root_context(&d);
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(coder, "coder")
        }).unwrap();
        let lane = register_context(&d, Some("lane"), Some(root), ann);
        let fork = register_context(&d, Some("lane-fork"), Some(lane), ann);
        register_context(&d, Some("bare"), None, ann);
        {
            let db = d.kernel_db().lock();
            db.update_performer(lane, Some(coder)).unwrap();
            db.copy_context_character(lane, fork).unwrap();
        }
        let info = d.dispatch(&[s("context"), s("info"), s("lane-fork")], &caller_with_context(lane)).await;
        assert!(info.is_ok(), "{}", info.message());
        assert!(info.message().contains(&format!("Supervisor: lane ({}), played by coder", lane.short())), "{}", info.message());
        let KjResult::Ok { data: Some(data), .. } = &info else { panic!("expected data") };
        assert_eq!(data["performer_name"], "coder");
        assert_eq!(data["supervisor"]["character"], "coder");
        assert_eq!(data["supervisor"]["context"], lane.to_hex());
        let lane_info = d.dispatch(&[s("context"), s("info"), s("lane")], &caller_with_context(lane)).await;
        let KjResult::Ok { data: Some(lane_data), .. } = &lane_info else { panic!("expected data") };
        assert_eq!(lane_data["supervisor"]["character"], "ann");

        let bare_info = d.dispatch(&[s("context"), s("info"), s("bare")], &caller_with_context(lane)).await;
        assert!(!bare_info.message().contains("Supervisor:"), "{}", bare_info.message());
        let KjResult::Ok { data: Some(bare_data), .. } = &bare_info else { panic!("expected data") };
        assert!(bare_data["supervisor"].is_null());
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
            .create_document(ctx, crate::DocKind::Conversation, None)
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
                .create_document(ctx, crate::DocKind::Conversation, None)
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
            .create_document(ctx, crate::DocKind::Conversation, None)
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
            .dispatch(&[s("context"), s("rebind")], &performer_caller(&d, ctx))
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
            .dispatch(&[s("context"), s("rebind")], &performer_caller(&d, ctx))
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
            .broker()
            .register(
                std::sync::Arc::new(crate::mcp::servers::BuiltinToolSearchServer::new(
                    std::sync::Arc::downgrade(d.kernel().broker()),
                    d.block_store().clone(),
                )),
                crate::mcp::InstancePolicy::for_kernel(d.kernel()),
            )
            .await
            .expect("register builtin.tool_search");
        install_rc_script_file(&d, "/config/rc/test/create/S10-binding.kai", "kj binding allow \"builtin.tool_search\"\n").await;
        let ctx = register_context(&d, Some("broken"), None, PrincipalId::new());
        crate::kj::test_helpers::perform_with_rc_dir(&d, ctx, "test");
        d.kernel_db().lock().delete_context_binding(ctx).expect("delete the binding row");

        let result = d.dispatch(&[s("context"), s("rebind")], &performer_caller(&d, ctx)).await;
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
            .dispatch(&[s("context"), s("rebind")], &performer_caller(&d, ctx))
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
            .dispatch(&[s("context"), s("rebind")], &performer_caller(&d, ctx))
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

    #[tokio::test]
    async fn context_list_hides_private_and_restricts_all_to_user_key() {
        use crate::kj::{KjCaller, KjResult};
        let d = test_dispatcher().await;
        let (owner, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
        let caller = KjCaller {
            inv: crate::invocation::Invocation { principal_id: owner, actor_id: owner, ..caller_with_context(console).inv },
            ..caller_with_context(console)
        };
        let _pub_ctx = register_context(&d, Some("work-main"), Some(console), owner);
        let _priv_ctx = register_context(&d, Some("private-notes"), Some(console), owner);

        let default_res = d.dispatch(&[s("context"), s("list")], &caller).await;
        assert!(default_res.is_ok(), "{}", default_res.message());
        assert!(default_res.message().contains("work-main"));
        assert!(!default_res.message().contains("private-notes"), "private-* must be hidden: {}", default_res.message());

        let denied = d.dispatch(&[s("context"), s("list"), s("--all")], &caller).await;
        assert!(!denied.is_ok(), "--all without verified user key must refuse: {denied:?}");

        d.kernel().register_session_user_key(caller.inv.session_id, std::sync::Arc::new(|| true));
        let all_res = d.dispatch(&[s("context"), s("list"), s("--all")], &caller).await;
        assert!(all_res.is_ok(), "{}", all_res.message());
        assert!(all_res.message().contains("work-main") && all_res.message().contains("private-notes"), "{}", all_res.message());
        let _ = KjResult::ok("");
    }

    #[tokio::test]
    async fn isolated_context_hides_from_non_owners_and_blocks_drift_bidirectionally() {
        use crate::kj::{KjCaller, KjResult};
        use crate::runtime::console_assist::{OwnerUserKey, ReadAs, may_read_context};
        use kaijutsu_types::ContextId;
        let d = test_dispatcher().await;
        let (owner, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
        let stranger = PrincipalId::new();
        let owner_caller = KjCaller {
            inv: crate::invocation::Invocation { principal_id: owner, actor_id: owner, ..caller_with_context(console).inv },
            ..caller_with_context(console)
        };
        let mut op = crate::mcp::ContextToolBinding::new();
        op.grant(crate::mcp::Capability::Operator);
        op.grant(crate::mcp::Capability::Drift);
        d.kernel_db().lock().upsert_context_binding(console, &op).unwrap();
        let created = d.dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("vault"), s("--isolated")], &owner_caller).await;
        assert!(created.is_ok(), "{}", created.message());
        let vault_id = match created {
            KjResult::Ok { data: Some(ref data), .. } => ContextId::parse(data["context_id"].as_str().unwrap()).unwrap(),
            other => panic!("{other:?}"),
        };
        let prefix_ctx = register_context(&d, Some("isolated-pocket"), Some(console), owner);
        let peer_ctx = register_context(&d, Some("peer-lane"), Some(console), stranger);

        for iso in [vault_id, prefix_ctx] {
            let db = d.kernel_db().lock();
            assert!(may_read_context(&db, iso, &ReadAs::Other).is_err(), "non-owner must get opaque refusal");
            assert!(may_read_context(&db, iso, &ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(stranger))).is_err());
            assert!(may_read_context(&db, iso, &ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(owner))).is_ok());
        }

        // Hidden from default listings for non-owners.
        let non_owner = KjCaller {
            inv: crate::invocation::Invocation { principal_id: stranger, actor_id: stranger, ..caller_with_context(peer_ctx).inv },
            ..caller_with_context(peer_ctx)
        };
        let list = d.dispatch(&[s("context"), s("list")], &non_owner).await;
        assert!(!list.message().contains("vault") && !list.message().contains("isolated-pocket"), "{}", list.message());

        // Inbound drift refused for non-owner and even owner without verified user key.
        let inbound_non = d.dispatch(&[s("drift"), s("push"), vault_id.to_hex(), s("hi")], &non_owner).await;
        assert!(!inbound_non.is_ok(), "inbound drift to isolated must refuse: {inbound_non:?}");
        let inbound_no_key = d.dispatch(&[s("drift"), s("push"), vault_id.to_hex(), s("hi")], &owner_caller).await;
        assert!(!inbound_no_key.is_ok(), "inbound drift without user key must refuse: {inbound_no_key:?}");

        // Outbound drift from isolated without user key refused.
        let from_iso = KjCaller {
            inv: crate::invocation::Invocation { principal_id: owner, actor_id: owner, ..caller_with_context(vault_id).inv },
            ..caller_with_context(vault_id)
        };
        let outbound_no_key = d.dispatch(&[s("drift"), s("push"), peer_ctx.to_hex(), s("leak")], &from_iso).await;
        assert!(!outbound_no_key.is_ok(), "outbound drift from isolated without user key must refuse: {outbound_no_key:?}");

        // Direct verified OwnerUserKey can drift into and out of its own isolated context.
        d.kernel().register_session_user_key(owner_caller.inv.session_id, std::sync::Arc::new(|| true));
        let inbound_ok = d.dispatch(&[s("drift"), s("push"), vault_id.to_hex(), s("allowed")], &owner_caller).await;
        assert!(inbound_ok.is_ok(), "owner user key inbound drift should succeed: {}", inbound_ok.message());
    }
}
