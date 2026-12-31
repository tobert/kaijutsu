//! Unified `kj` verb matrix: one declarative table for effect, caller scope,
//! capability expression, Ring 0 person rule, and builtin gate fast-path.
//!
//! Replaces the four overlapping tables that previously lived in `effect.rs`
//! (`QUIET_READS`), `house.rs`, `person.rs` (`VERBS`, `CATALOG_EDIT`), and
//! `mod.rs` (`destroy_refusal`). See `docs/verb-matrix.md` and `docs/rings.md`.

use clap::parser::ValueSource;

use crate::mcp::{Capability, ContextToolBinding, InstanceId};

use super::effect;

/// Top-level verb aliases normalized before matrix lookup and help filtering.
pub(crate) const VERB_ALIASES: &[(&str, &str)] = &[("ctx", "context"), ("ws", "workspace")];

/// Canonical top-level verb name for `word`, resolving [`VERB_ALIASES`].
pub(crate) fn canonical_top_verb(word: &str) -> &str {
    VERB_ALIASES
        .iter()
        .find(|(alias, _)| *alias == word)
        .map_or(word, |(_, verb)| verb)
}

/// One row of [`VERB_MATRIX`], keyed by canonical space-joined `clap` leaf path.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VerbSpec {
    /// Canonical `clap` leaf path, e.g. `"backend model set"`, `"audio render"`.
    pub leaf: &'static str,
    /// Effect classification: read, write, destroy, or flag-conditional.
    #[cfg_attr(not(test), allow(dead_code))]
    pub effect: EffectRule,
    /// Ring 1 caller-to-context relationship checked before spending any loadout.
    pub caller_scope: CallerScope,
    /// Ring 2 capability expression evaluated over effective `ContextToolBinding`.
    pub capability: CapExpr,
    /// Ring 0 conservation rule ("changes Kaijutsu itself"; requires `OwnerUserKey`).
    pub person_rule: PersonRule,
    /// Ring 2 builtin gate fast-path.
    pub gate_fast_path: GateFastPath,
}

/// How a leaf's [`effect::Effect`] depends on parsed arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffectRule {
    Read,
    Write,
    Destroy,
    /// Read unless `flag` is given on the command line (e.g. `cas get --out`).
    FlagWrite { flag: &'static str },
    /// Write unless `flag` is given on the command line (e.g. `price import --dry-run`).
    FlagRead { flag: &'static str },
    /// Complex multi-flag rule delegated to the typed `Classify` impl.
    Custom,
}

/// Ring 1 caller-to-context scope checked before Ring 2 loadout evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallerScope {
    /// Pure parser, global, or CAS reads needing no authority on caller context.
    ContextFree,
    /// Caller holds `holds_context_authority(caller, current_ctx)`.
    OwnContext,
    /// `ContextFree` unless `flag` is given on the command line, in which case `OwnContext`.
    FlagOwnContext { flag: &'static str },
    /// Caller holds `OwnContext` on target or governs target along `contexts.senpai_ctx`.
    GovernedTarget {
        target_arg: Option<&'static str>,
        act: GovernedAct,
    },
    /// Client-placed context plus attached `driver/<ctx>` or live lineage root.
    SidecarDriver,
    /// `OwnContext` / `Supervise` or `EnrolledBootstrap` on owner's root console.
    EnrolledOrOwn(SeatBootstrapShape),
    /// Direct live person (`person_at_hand`) only (e.g. `db backup`, `binding refresh`).
    PersonDirect,
}

/// Action kind for [`CallerScope::GovernedTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GovernedAct {
    Drive,
    Configure,
}

/// Bootstrap verb shape permitted for an enrolled agent key at its owner's root console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatBootstrapShape {
    SessionAttach,
    SessionRead,
    ContextCreate,
    CharacterShow,
    ContextArchive,
}

/// Capability token referenced in [`CapExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapToken {
    House,
    Supervise,
    /// `Supervise` when acting on a direct actor; checked with target scope in Ring 1.
    SuperviseDirectActor,
    /// `Supervise` when configuring an owned actor.
    SuperviseOwnActor,
    Drive,
    Transport,
    Listen,
    Render,
    Cc,
    Fork,
    Drift,
    Catalog,
    ConfigWrite,
    Operator,
    System,
    Tool {
        instance: &'static str,
        tool: &'static str,
    },
}

/// Ring 2 capability expression evaluated over an effective `ContextToolBinding`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapExpr {
    Open,
    Cap(CapToken),
    Any(&'static [CapExpr]),
    All(&'static [CapExpr]),
    /// True when the caller holds `Catalog` and only inert flags (with inert
    /// `--clear` field values) on an existing non-guardian model row are present.
    CatalogInertOnly,
    /// True when a client-session context attaches a subagent under its own session.
    SubagentOwnSession,
}

/// Ring 0 conservation rule requiring a verified live person (`OwnerUserKey`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersonRule {
    Open,
    Always,
    WhenFlags {
        person: &'static [&'static str],
        open: &'static [&'static str],
    },
    /// Passes without an ask when `config_writes(caller)` covers `path_arg`.
    UnlessConfigWriteGrant { path_arg: &'static str },
    /// Passes without an ask only on an existing non-guardian model row with inert flags.
    UnlessCatalogInert {
        row_args: [&'static str; 2],
        inert_flags: &'static [&'static str],
        person_flags: &'static [&'static str],
    },
}

/// Ring 2 builtin gate fast-path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateFastPath {
    None,
    Read,
    SupervisorEdgeDrift,
    DirectActorArchive,
    SessionBootstrap,
}

/// Extra context supplied when evaluating [`CapExpr`] at dispatch or help time.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CapEvalContext {
    /// True when projecting `kj help` (conditional predicates evaluate conservatively).
    pub for_help: bool,
    /// True when a `backend model set` invocation passed only inert flags (and
    /// only inert `--clear` field values) on an existing non-guardian model row.
    pub catalog_inert_edit: bool,
    /// True when `session attach --subagent` targets the caller's own session.
    pub subagent_own_session: bool,
}

/// Inert `kj backend model set` argument ids editable under `Catalog` without
/// a person ask (on an existing non-guardian, non-judge model row).
/// Note: `--clear` takes field-name values validated by [`clear_values_are_inert`].
pub(crate) const BACKEND_MODEL_INERT_FLAGS: &[&str] = &[
    "context_window",
    "max_tokens",
    "effort",
    "thinking_budget",
    "thinking_style",
    "clear",
];

/// Exact `--clear <field>` values allowed under `CatalogInertOnly` / `UnlessCatalogInert`.
pub(crate) const BACKEND_MODEL_CLEAR_INERT_FIELDS: &[&str] = &[
    "max-tokens",
    "effort",
    "thinking-budget",
    "thinking-style",
];

/// Non-inert `kj backend model set` argument ids requiring `House + ConfigWrite` + person ask.
pub(crate) const BACKEND_MODEL_PERSON_FLAGS: &[&str] = &[
    "extra",
    "temperature",
    "top_p",
    "embedding_profile",
];

/// True when every `--clear` value passed on the command line is inert.
/// Returns `true` when `--clear` was not passed at all.
pub(crate) fn clear_values_are_inert(matches: &clap::ArgMatches) -> bool {
    if !matches.try_contains_id("clear").unwrap_or(false)
        || matches.value_source("clear") != Some(ValueSource::CommandLine)
    {
        return true;
    }
    match matches.try_get_many::<String>("clear") {
        Ok(Some(values)) => {
            values.into_iter().all(|v| BACKEND_MODEL_CLEAR_INERT_FIELDS.contains(&v.as_str()))
        }
        _ => false,
    }
}

/// True when a parsed `backend model set` invocation touches only inert flags
/// (including every `--clear` value) and passes at least one change.
pub(crate) fn backend_model_set_flags_are_inert(matches: &clap::ArgMatches) -> bool {
    let given = |id: &str| {
        matches.try_contains_id(id).unwrap_or(false)
            && matches.value_source(id) == Some(ValueSource::CommandLine)
    };
    if BACKEND_MODEL_PERSON_FLAGS.iter().any(|id| given(id)) {
        return false;
    }
    if !clear_values_are_inert(matches) {
        return false;
    }
    let any_inert = BACKEND_MODEL_INERT_FLAGS.iter().any(|id| given(id));
    if !any_inert {
        return false;
    }
    // Reject any unrecognized command-line argument so a new CLI flag fails closed.
    let mut cmd = effect::cached_kj_args_command();
    for word in ["backend", "model", "set"] {
        let Some(below) = cmd.find_subcommand(word) else { return false };
        cmd = below.clone();
    }
    cmd.get_arguments()
        .map(|arg| arg.get_id().as_str())
        .filter(|id| *id != "help")
        .all(|id| {
            !given(id)
                || id == "backend"
                || id == "model"
                || BACKEND_MODEL_INERT_FLAGS.contains(&id)
        })
}

// Reusable CapExpr constants so the matrix stays readable and compact.
const OPEN: CapExpr = CapExpr::Open;
const HOUSE: CapExpr = CapExpr::Cap(CapToken::House);
const SUPERVISE: CapExpr = CapExpr::Cap(CapToken::Supervise);
const DRIVE: CapExpr = CapExpr::Cap(CapToken::Drive);
const TRANSPORT: CapExpr = CapExpr::Cap(CapToken::Transport);
const FORK: CapExpr = CapExpr::Cap(CapToken::Fork);
const DRIFT: CapExpr = CapExpr::Cap(CapToken::Drift);
const CC: CapExpr = CapExpr::Cap(CapToken::Cc);
const SYSTEM: CapExpr = CapExpr::Cap(CapToken::System);
const HOUSE_AND_CONFIG_WRITE: CapExpr = CapExpr::All(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::ConfigWrite),
]);
const HOUSE_AND_OPERATOR: CapExpr = CapExpr::All(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Operator),
]);
const HOUSE_AND_SYSTEM: CapExpr = CapExpr::All(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::System),
]);
const HOUSE_OR_CATALOG: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Catalog),
]);
const HOUSE_OR_LISTEN: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Listen),
]);
const HOUSE_OR_RENDER: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Render),
]);
const PRICE_WRITE_CAP: CapExpr = CapExpr::Any(&[
    HOUSE_AND_CONFIG_WRITE,
    CapExpr::Cap(CapToken::Catalog),
]);
const BACKEND_MODEL_SET_CAP: CapExpr = CapExpr::Any(&[
    HOUSE_AND_CONFIG_WRITE,
    CapExpr::CatalogInertOnly,
]);
const HOUSE_OR_SUPERVISE: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Supervise),
]);
const SESSION_ATTACH_CAP: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Supervise),
    CapExpr::SubagentOwnSession,
]);
const DRIVE_OR_SUPERVISE_DIRECT: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::Drive),
    CapExpr::Cap(CapToken::SuperviseDirectActor),
]);
const CONTEXT_SET_CAP: CapExpr = CapExpr::Any(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Operator),
    CapExpr::Cap(CapToken::SuperviseOwnActor),
]);
const POLICY_SET_CAP: CapExpr = CapExpr::All(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Tool { instance: "builtin.policy", tool: "policy_set" }),
]);
const BLOCK_CREATE_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.block", tool: "block_create" });
const BLOCK_APPEND_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.block", tool: "block_append" });
const BLOCK_EDIT_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.block", tool: "block_edit" });
const BLOCK_STATUS_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.block", tool: "block_status" });
const BLOCK_REPROJECT_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.block", tool: "block_reproject" });
const FILE_EDIT_CAP: CapExpr = CapExpr::Cap(CapToken::Tool { instance: "builtin.file", tool: "edit" });
const SWAP_WRITE_CAP: CapExpr = CapExpr::All(&[
    CapExpr::Cap(CapToken::House),
    CapExpr::Cap(CapToken::Tool { instance: "builtin.file", tool: "edit" }),
]);
const WORKER_OPEN_WRITE: PersonRule = PersonRule::Open;

macro_rules! v {
    ($leaf:expr, $eff:expr, $scope:expr, $cap:expr, $person:expr, $fast:expr) => {
        VerbSpec {
            leaf: $leaf,
            effect: $eff,
            caller_scope: $scope,
            capability: $cap,
            person_rule: $person,
            gate_fast_path: $fast,
        }
    };
}

use CallerScope::*;
use EffectRule::*;
use GateFastPath as GF;
use GovernedAct as GA;
use PersonRule::*;
use SeatBootstrapShape as SB;

/// Single declarative authorization and effect matrix covering every `clap` leaf
/// in `effect::cached_kj_args_command()`. Verified bijectively by
/// `kj::reflect::tests::every_clap_leaf_is_in_matrix_bijectively`.
pub(crate) const VERB_MATRIX: &[VerbSpec] = &[
    // actor (house / supervisor)
    v!("actor cancel",  Write,   OwnContext, HOUSE, Open, GF::None),
    v!("actor list",    Read,    OwnContext, HOUSE, Open, GF::None),
    v!("actor retire",  Destroy, OwnContext, HOUSE, Open, GF::DirectActorArchive),
    v!("actor show",    Read,    OwnContext, HOUSE, Open, GF::None),
    v!("actor suspend", Write,   OwnContext, HOUSE, Open, GF::None),
    v!("actor wake",    Write,   OwnContext, HOUSE, Open, GF::None),

    // alias (house)
    v!("alias list",   Read,  OwnContext, HOUSE,                 Open,   GF::None),
    v!("alias remove", Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("alias set",    Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),

    // artifact (worker; revision-scoped private drafts and explicit shares)
    v!("artifact get",     FlagWrite { flag: "out" }, FlagOwnContext { flag: "out" }, OPEN, Open, GF::Read),
    v!("artifact history", Read,  ContextFree, OPEN, Open, GF::Read),
    v!("artifact info",    Read,  ContextFree, OPEN, Open, GF::Read),
    v!("artifact keep",    Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact list",    Read,  ContextFree, OPEN, Open, GF::Read),
    v!("artifact put",     Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact release", Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact restore", Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact revoke",  Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact share",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("artifact update",  Write, OwnContext,  OPEN, Open, GF::None),

    // attach (house)
    v!("attach", Write, OwnContext, HOUSE, Open, GF::None),

    // audio (house / listen / render)
    v!("audio beats",       Read,  OwnContext, HOUSE,           Open, GF::None),
    v!("audio devices",     Read,  OwnContext, HOUSE_OR_LISTEN, Open, GF::None),
    v!("audio keep",        Write, OwnContext, HOUSE,           Open, GF::None),
    v!("audio keep-cancel", Write, OwnContext, HOUSE,           Open, GF::None),
    v!("audio keep-retry",  Write, OwnContext, HOUSE,           Open, GF::None),
    v!("audio keep-status", Read,  OwnContext, HOUSE,           Open, GF::None),
    v!("audio notes",       Read,  OwnContext, HOUSE_OR_LISTEN, Open, GF::None),
    v!("audio render",      Write, OwnContext, HOUSE_OR_RENDER, Open, GF::None),
    v!("audio snapshot",    Write, OwnContext, HOUSE,           Open, GF::None),

    // backend (house / catalog)
    v!("backend decide",       Write, OwnContext, HOUSE,                 Open,   GF::None),
    v!("backend list",         Read,  OwnContext, HOUSE_OR_CATALOG,      Open,   GF::None),
    v!("backend login",        Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("backend logout",       Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("backend model remove", Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("backend model set",    Write, OwnContext, BACKEND_MODEL_SET_CAP, UnlessCatalogInert {
        row_args: ["backend", "model"],
        inert_flags: BACKEND_MODEL_INERT_FLAGS,
        person_flags: BACKEND_MODEL_PERSON_FLAGS,
    }, GF::None),
    v!("backend remove",       Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("backend set",          Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("backend show",         Read,  OwnContext, HOUSE,                 Open,   GF::None),

    // binding (house)
    v!("binding allow",   Write, OwnContext,   HOUSE, Always, GF::None),
    v!("binding profile", Read,  OwnContext,   HOUSE, Open,   GF::None),
    v!("binding refresh", Write, PersonDirect, HOUSE, Always, GF::None),
    v!("binding reset",   Write, OwnContext,   HOUSE, Open,   GF::None),
    v!("binding revoke",  Write, OwnContext,   HOUSE, Open,   GF::None),
    v!("binding show",    Read,  OwnContext,   HOUSE, Open,   GF::None),

    // block (worker)
    v!("block append",       Write, OwnContext, BLOCK_APPEND_CAP,    WORKER_OPEN_WRITE, GF::None),
    v!("block cat",          FlagWrite { flag: "out" }, FlagOwnContext { flag: "out" }, OPEN, Open, GF::Read),
    v!("block count",        Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block create",       Write, OwnContext, BLOCK_CREATE_CAP,    WORKER_OPEN_WRITE, GF::None),
    v!("block diff",         Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block edit delete",  Write, OwnContext, BLOCK_EDIT_CAP,      WORKER_OPEN_WRITE, GF::None),
    v!("block edit insert",  Write, OwnContext, BLOCK_EDIT_CAP,      WORKER_OPEN_WRITE, GF::None),
    v!("block edit replace", Write, OwnContext, BLOCK_EDIT_CAP,      WORKER_OPEN_WRITE, GF::None),
    v!("block history",      Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block inspect",      Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block list",         Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block original",     FlagWrite { flag: "out" }, FlagOwnContext { flag: "out" }, OPEN, Open, GF::Read),
    v!("block read",         Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block render",       Read,  ContextFree, OPEN,               Open, GF::Read),
    v!("block reproject",    Write, OwnContext, BLOCK_REPROJECT_CAP, WORKER_OPEN_WRITE, GF::None),
    v!("block status",       Write, OwnContext, BLOCK_STATUS_CAP,    WORKER_OPEN_WRITE, GF::None),

    // board (worker)
    v!("board add-note", Write, OwnContext,  OPEN, Open, GF::None),
    v!("board archive",  Write, OwnContext,  OPEN, Open, GF::None),
    v!("board create",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("board edit",     Write, OwnContext,  OPEN, Open, GF::None),
    v!("board hide",     Write, OwnContext,  OPEN, Open, GF::None),
    v!("board list",     Read,  ContextFree, OPEN, Open, GF::Read),
    v!("board lock",     Write, OwnContext,  OPEN, Open, GF::None),
    v!("board notes",    Read,  ContextFree, OPEN, Open, GF::Read),
    v!("board pin",      Write, OwnContext,  OPEN, Open, GF::None),
    v!("board post",     Write, OwnContext,  OPEN, Open, GF::None),
    v!("board promote",  Write, OwnContext,  OPEN, Open, GF::None),
    v!("board read",     Read,  ContextFree, OPEN, Open, GF::Read),
    v!("board recent",   Read,  OwnContext,  OPEN, Open, GF::None),
    v!("board reopen",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("board reply",    Write, OwnContext,  OPEN, Open, GF::None),
    v!("board resolve",  Write, OwnContext,  OPEN, Open, GF::None),
    v!("board search",   Read,  OwnContext,  OPEN, Open, GF::None),
    v!("board set",      Write, OwnContext,  OPEN, Open, GF::None),
    v!("board topics",   Read,  OwnContext,  OPEN, Open, GF::None),
    v!("board unhide",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("board unlock",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("board unpin",    Write, OwnContext,  OPEN, Open, GF::None),

    // cache (worker)
    v!("cache add",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("cache clear", Write, OwnContext,  OPEN, Open, GF::None),
    v!("cache list",  Read,  ContextFree, OPEN, Open, GF::Read),

    // cas (worker; put and rm require operator; gc requires house + operator)
    v!("cas gc",   FlagRead { flag: "dry_run" }, OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("cas get",  FlagWrite { flag: "out" }, FlagOwnContext { flag: "out" }, OPEN, Open, GF::Read),
    v!("cas info", Read,  ContextFree, OPEN, Open, GF::Read),
    v!("cas list", Read,  ContextFree, OPEN, Open, GF::Read),
    v!("cas log",  Read,  ContextFree, OPEN, Open, GF::Read),
    v!("cas put",  Write, OwnContext,  CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("cas rm",   Write, OwnContext,  CapExpr::Cap(CapToken::Operator), Open, GF::None),

    v!("catalog audit", Read, OwnContext, HOUSE_OR_CATALOG, Open, GF::None),

    // cc (house / cc)
    v!("cc list", Read,  OwnContext, CapExpr::Any(&[HOUSE, CC]), Open, GF::None),
    v!("cc send", Write, OwnContext, CapExpr::Any(&[HOUSE, CC]), Open, GF::None),

    // character (supervisor / catalog for list+show)
    v!("character create", Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), WhenFlags {
        person: &["root", "model", "rc_dir", "guardian", "from"],
        open: &["name", "max_tokens"],
    }, GF::None),
    v!("character list", Read, OwnContext, CapExpr::Any(&[HOUSE, SUPERVISE, CapExpr::Cap(CapToken::Catalog)]), Open, GF::None),
    v!("character model hosted remove", Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),
    v!("character model hosted set",    Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),
    v!("character model set",           Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),
    v!("character model show",          Read,  OwnContext, HOUSE_OR_SUPERVISE, Open, GF::None),
    v!("character model unset",         Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),
    v!("character retire",              Destroy, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Open, GF::None),
    v!("character set", Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), WhenFlags {
        person: &["root", "no_root", "rc_dir", "console", "no_console", "guardian", "no_guardian", "cas", "no_cas"],
        open: &["name", "pings", "no_pings"],
    }, GF::None),
    v!("character show",       Read,  EnrolledOrOwn(SB::CharacterShow), CapExpr::Any(&[HOUSE, SUPERVISE, CapExpr::Cap(CapToken::Catalog)]), Open, GF::SessionBootstrap),
    v!("character slot list",  Read,  OwnContext, HOUSE_OR_SUPERVISE, Open, GF::None),
    v!("character slot set",   Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),
    v!("character slot unset", Write, OwnContext, CapExpr::All(&[HOUSE_OR_SUPERVISE, CapExpr::Cap(CapToken::ConfigWrite)]), Always, GF::None),

    // config (house / catalog for list+show)
    v!("config list",  Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("config reset", Write, OwnContext, HOUSE, UnlessConfigWriteGrant { path_arg: "path" }, GF::None),
    v!("config show",  Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),

    // context (worker; target-level rules checked in handler)
    v!("context archive",       Destroy, EnrolledOrOwn(SB::ContextArchive), OPEN, Open, GF::DirectActorArchive),
    v!("context conclude",      Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context control add",   Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context control clear", Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context control list",  Read,    OwnContext,  OPEN, Open, GF::None),
    v!("context control rm",    Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context create",        Write,   EnrolledOrOwn(SB::ContextCreate), OPEN, WhenFlags {
        person: &["guardian"],
        open: &["character", "name", "parent", "supervisor", "execution", "workspace", "isolated", "cwd_optional", "cwd", "env"],
    }, GF::None),
    v!("context current",       Read,    ContextFree, OPEN, Open, GF::Read),
    v!("context demote",        Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context hydrate",       Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context info",          Read,    ContextFree, OPEN, Open, GF::None),
    v!("context list",          Read,    ContextFree, OPEN, Open, GF::Read),
    v!("context log",           Read,    ContextFree, OPEN, Open, GF::Read),
    v!("context pause",         Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context promote",       Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context prompt",        Read,    ContextFree, OPEN, Open, GF::Read),
    v!("context rebind",        Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context rename",        Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context resume",        Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context retag",         Destroy, OwnContext,  OPEN, Open, GF::None),
    v!("context rotate",        FlagRead { flag: "dry_run" }, OwnContext, OPEN, Open, GF::None),
    v!("context scratch",       Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context set",           Write,   GovernedTarget { target_arg: Some("context"), act: GA::Configure }, CONTEXT_SET_CAP, WhenFlags {
        person: &["guardian", "no_guardian", "egress_allow", "supervisor"],
        open: &["context", "egress_deny", "cwd", "env"],
    }, GF::None),
    v!("context status",        Read,    OwnContext,  OPEN, Open, GF::None),
    v!("context switch",        Write,   ContextFree, OPEN, Open, GF::None),
    v!("context turns",         Read,    ContextFree, OPEN, Open, GF::Read),
    v!("context unset",         Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context wake-cancel",   Write,   OwnContext,  OPEN, Open, GF::None),
    v!("context wake-status",   Read,    OwnContext,  OPEN, Open, GF::None),

    // council (house)
    v!("council build", Write, OwnContext, HOUSE, Open, GF::None),

    // cp (house + operator)
    v!("cp", Write, OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),

    // db (house + operator; backup is PersonDirect)
    v!("db backup",     Write, PersonDirect, HOUSE_AND_OPERATOR, Always, GF::None),
    v!("db checkpoint", Write, OwnContext,   HOUSE_AND_OPERATOR, Open,   GF::None),

    // decide (house)
    v!("decide ask",     Custom, OwnContext, HOUSE, Open, GF::None),
    v!("decide compare", Custom, OwnContext, HOUSE, Open, GF::None),
    v!("decide report",  Read,   OwnContext, HOUSE, Open, GF::None),

    // diff (worker)
    v!("diff", Read, OwnContext, OPEN, Open, GF::None),

    // doc (house; create/delete require operator)
    v!("doc create", Write,   OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("doc delete", Destroy, OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("doc list",   Read,    OwnContext, HOUSE,              Open, GF::None),
    v!("doc tree",   Read,    OwnContext, HOUSE,              Open, GF::None),

    // drift (worker; handler checks `drift` cap where needed)
    v!("drift assignments", Read,  OwnContext, OPEN,  Open, GF::None),
    v!("drift cancel",      Write, OwnContext, DRIFT, Open, GF::None),
    v!("drift edge rm",     Write, OwnContext, DRIFT, Open, GF::None),
    v!("drift flush",       Write, OwnContext, DRIFT, Open, GF::None),
    v!("drift history",     Read,  OwnContext, OPEN,  Open, GF::None),
    v!("drift merge",       Write, OwnContext, DRIFT, Open, GF::None),
    v!("drift notify",      Write, OwnContext, DRIFT, Open, GF::SupervisorEdgeDrift),
    v!("drift pull",        Write, OwnContext, DRIFT, Open, GF::None),
    v!("drift push",        Write, OwnContext, DRIFT, Open, GF::SupervisorEdgeDrift),
    v!("drift queue",       Read,  OwnContext, OPEN,  Open, GF::None),

    // drive (supervisor/worker; House never substitutes for Drive)
    v!("drive", Write, GovernedTarget { target_arg: Some("target"), act: GA::Drive }, DRIVE_OR_SUPERVISE_DIRECT, Open, GF::None),

    // embedding (house; set/off require config-write)
    v!("embedding off",  Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("embedding set",  Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("embedding show", Read,  OwnContext, HOUSE,                  Open,   GF::None),

    // fork (worker)
    v!("fork", Write, OwnContext, FORK, Open, GF::None),

    // gate (house / catalog for status+check)
    v!("gate check",  Read,  OwnContext, HOUSE_OR_CATALOG,       Open, GF::None),
    v!("gate replay", Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Open, GF::None),
    v!("gate status", Read,  OwnContext, HOUSE_OR_CATALOG,       Open, GF::None),

    // handoff (worker)
    v!("handoff note",    Write, OwnContext, OPEN, Open, GF::None),
    v!("handoff signoff", Write, OwnContext, OPEN, Open, GF::None),
    v!("handoff tail",    Read,  OwnContext, OPEN, Open, GF::None),

    // hook (house; add/remove require config-write)
    v!("hook add",    Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("hook list",   Read,  OwnContext, HOUSE,                  Open,   GF::None),
    v!("hook remove", Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("hook show",   Read,  OwnContext, HOUSE,                  Open,   GF::None),

    // interrupt (supervisor/worker; House never substitutes for Drive)
    v!("interrupt", Write, GovernedTarget { target_arg: Some("target"), act: GA::Drive }, DRIVE_OR_SUPERVISE_DIRECT, Open, GF::None),

    // kaish (worker)
    v!("kaish primer", Read, ContextFree, OPEN, Open, GF::Read),

    // ledger (supervisor / house)
    v!("ledger allow", Write, OwnContext, HOUSE_OR_SUPERVISE, WhenFlags {
        person: &["remember"],
        open: &["request_id", "family", "verbose", "json"],
    }, GF::None),
    v!("ledger bumps",      Read,  OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger cancel",     Write, OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger deny",       Write, OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger escalate",   Write, OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger forget",     Write, OwnContext, HOUSE_OR_SUPERVISE, Always, GF::None),
    v!("ledger list",       Read,  OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger rules",      Read,  OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger runs",       Read,  OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger show",       Read,  OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),
    v!("ledger signal add", Write, OwnContext, HOUSE_OR_SUPERVISE, Open,   GF::None),

    // mcp (house; mutations require config-write)
    v!("mcp list",    Read,  OwnContext, HOUSE,                  Open,   GF::None),
    v!("mcp login",   Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("mcp logout",  Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("mcp reload",  Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),
    v!("mcp restart", Write, OwnContext, HOUSE_AND_CONFIG_WRITE, Always, GF::None),

    // midi (house / listen)
    v!("midi identify",   Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi list",       Read,  OwnContext, HOUSE_OR_LISTEN, Open, GF::None),
    v!("midi panic",      Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi send cc",    Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi send note",  Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi send pc",    Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi send sysex", Write, OwnContext, HOUSE,           Open, GF::None),
    v!("midi show",       Read,  OwnContext, HOUSE_OR_LISTEN, Open, GF::None),

    // models (worker)
    v!("models", Read, ContextFree, OPEN, Open, GF::Read),

    // ping (worker)
    v!("ping", Write, OwnContext, OPEN, Open, GF::None),

    // play (house)
    v!("play", Write, OwnContext, HOUSE, Open, GF::None),

    // policy (house; set requires builtin.policy:policy_set)
    v!("policy set",  Write, OwnContext, POLICY_SET_CAP, Always, GF::None),
    v!("policy show", Read,  OwnContext, HOUSE,          Open,   GF::None),

    // preset (house; writes require operator)
    v!("preset list",   Read,    OwnContext, HOUSE,              Open, GF::None),
    v!("preset remove", Destroy, OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("preset reseed", Write,   OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("preset save",   Write,   OwnContext, HOUSE_AND_OPERATOR, Open, GF::None),
    v!("preset show",   Read,    OwnContext, HOUSE,              Open, GF::None),

    // price (house / catalog; live `import` checks `config-write` or `catalog` in handler while `--dry-run` needs only `house`)
    v!("price history",      Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("price import",       FlagRead { flag: "dry_run" }, OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("price list",         Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("price set",          Write, OwnContext, PRICE_WRITE_CAP,  Open, GF::None),
    v!("price set-tool",     Write, OwnContext, PRICE_WRITE_CAP,  Open, GF::None),
    v!("price tool-history", Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),

    // rc (house / catalog for list+plan+show)
    v!("rc add",  Write, OwnContext, HOUSE,            UnlessConfigWriteGrant { path_arg: "path" }, GF::None),
    v!("rc list", Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("rc plan", Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("rc rm",   Write, OwnContext, HOUSE,            UnlessConfigWriteGrant { path_arg: "path" }, GF::None),
    v!("rc show", Read,  OwnContext, HOUSE_OR_CATALOG, Open, GF::None),
    v!("rc skip", Write, OwnContext, HOUSE,            Open, GF::None),

    // roster (house)
    v!("roster list",   Read,  OwnContext, HOUSE, Open, GF::None),
    v!("roster status", Write, OwnContext, HOUSE, Open, GF::None),

    // search (worker)
    v!("search", Read, ContextFree, OPEN, Open, GF::Read),

    // session (supervisor / enrolled bootstrap / sidecar driver / own subagent)
    v!("session abandon-ask",    Write, SidecarDriver, OPEN, Open, GF::None),
    v!("session attach",         Write, EnrolledOrOwn(SB::SessionAttach), SESSION_ATTACH_CAP, Open, GF::SessionBootstrap),
    v!("session claim-turn",     Read,  SidecarDriver, OPEN, Open, GF::None),
    v!("session gate-tool",      Write, SidecarDriver, OPEN, Open, GF::None),
    v!("session list",           Read,  EnrolledOrOwn(SB::SessionRead), OPEN, Open, GF::SessionBootstrap),
    v!("session settle-turn",    Write, SidecarDriver, OPEN, Open, GF::None),
    v!("session show",           Read,  EnrolledOrOwn(SB::SessionRead), OPEN, Open, GF::SessionBootstrap),
    v!("session wait-interrupt", Read,  SidecarDriver, OPEN, Open, GF::None),

    // shadow (worker; describe requires builtin.block:block_create)
    v!("shadow describe", Write, OwnContext,  BLOCK_CREATE_CAP, Open, GF::None),
    v!("shadow list",     Read,  ContextFree, OPEN,             Open, GF::Read),

    // skill (worker)
    v!("skill list", Read, ContextFree, OPEN, Open, GF::None),
    v!("skill read", Read, ContextFree, OPEN, Open, GF::None),

    // stage (worker; commit requires drift)
    v!("stage commit",  Write, OwnContext,  DRIFT, Open, GF::None),
    v!("stage exclude", Write, OwnContext,  OPEN,  Open, GF::None),
    v!("stage include", Write, OwnContext,  OPEN,  Open, GF::None),
    v!("stage status",  Read,  ContextFree, OPEN,  Open, GF::Read),

    // swap (house; ack/discard require builtin.file:edit)
    v!("swap ack",     Write, OwnContext, SWAP_WRITE_CAP, Open, GF::None),
    v!("swap discard", Write, OwnContext, SWAP_WRITE_CAP, Open, GF::None),
    v!("swap list",    Read,  OwnContext, HOUSE,          Open, GF::None),

    // synth (worker)
    v!("synth", Custom, OwnContext, OPEN, Open, GF::None),

    // system (reads require system; writes require house + system)
    v!("system ps",      Read,  OwnContext, SYSTEM,           Open, GF::None),
    v!("system quiesce", Write, OwnContext, HOUSE_AND_SYSTEM, Open, GF::None),
    v!("system resume",  Write, OwnContext, HOUSE_AND_SYSTEM, Open, GF::None),
    v!("system status",  Read,  OwnContext, SYSTEM,           Open, GF::None),

    // tool (worker)
    v!("tool list",   Read,  OwnContext, OPEN, Open, GF::None),
    v!("tool load",   Write, OwnContext, OPEN, Open, GF::None),
    v!("tool search", Read,  OwnContext, OPEN, Open, GF::None),
    v!("tool show",   Read,  OwnContext, OPEN, Open, GF::None),

    // transport (list/work open to all; repeat requires Drive; others require Transport; House never substitutes)
    v!("transport attach",    Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport autostart", Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport clock",     Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport delete",    Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport detach",    Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport list",      Read,  ContextFree, OPEN,      Open, GF::Read),
    v!("transport ooda",      Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport pause",     Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport play",      Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport repeat",    Write, OwnContext,  DRIVE,     Open, GF::None),
    v!("transport rotate",    Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport stop",      Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport tempo",     Write, OwnContext,  TRANSPORT, Open, GF::None),
    v!("transport work",      Read,  ContextFree, OPEN,      Open, GF::Read),

    // vfs (worker)
    v!("vfs activity", Read, ContextFree, OPEN, Open, GF::None),
    v!("vfs snapshot", Read, ContextFree, OPEN, Open, GF::None),

    // vi (worker; insert/save require builtin.file:edit; keys checks can_write dynamically)
    v!("vi insert",    Write,  OwnContext, FILE_EDIT_CAP, Open, GF::None),
    v!("vi keys",      Write,  OwnContext, OPEN,          Open, GF::None),
    v!("vi list",      Read,   OwnContext, OPEN,          Open, GF::None),
    v!("vi open",      Write,  OwnContext, OPEN,          Open, GF::None),
    v!("vi quit",      Write,  OwnContext, OPEN,          Open, GF::None),
    v!("vi recover",   Custom, OwnContext, OPEN,          Open, GF::None),
    v!("vi registers", Read,   OwnContext, OPEN,          Open, GF::None),
    v!("vi save",      Write,  OwnContext, FILE_EDIT_CAP, Open, GF::None),
    v!("vi state",     Read,   OwnContext, OPEN,          Open, GF::None),

    // wait (worker)
    v!("wait", Read, OwnContext, OPEN, Open, GF::None),

    // watch (worker)
    v!("watch add",  Write, OwnContext,  OPEN, Open, GF::None),
    v!("watch list", Read,  ContextFree, OPEN, Open, GF::Read),
    v!("watch rm",   Write, OwnContext,  OPEN, Open, GF::None),
    v!("watch show", Read,  ContextFree, OPEN, Open, GF::Read),

    // whoami (worker)
    v!("whoami", Read, ContextFree, OPEN, Open, GF::Read),

    // workspace (list/show open; writes require operator)
    v!("workspace add",    Write,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace bind",   Write,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace create", Write,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace exports", Read,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace grant",  Write,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace list",   Read,    OwnContext, OPEN,                             Open, GF::None),
    v!("workspace project", Write,  OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace remove", Destroy, OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace revoke", Write,   OwnContext, CapExpr::Cap(CapToken::Operator), Open, GF::None),
    v!("workspace show",   Read,    OwnContext, OPEN,                             Open, GF::None),

    // surface (interactive surfaces over kaijutsu-surface)
    v!("surface alias add",   Write, OwnContext, OPEN, Open, GF::None),
    v!("surface alias clear", Write, OwnContext, OPEN, Open, GF::None),
    v!("surface alias rm",    Write, OwnContext, OPEN, Open, GF::None),
    v!("surface chart",       Write, OwnContext, OPEN, Open, GF::None),
    v!("surface context",     Write, OwnContext, OPEN, Open, GF::None),
    v!("surface cue",         Write, OwnContext, OPEN, Open, GF::None),
    v!("surface display",     Write, OwnContext, OPEN, Open, GF::None),
    v!("surface list",        Read,  OwnContext, OPEN, Open, GF::None),
    v!("surface monitor",     Write, OwnContext, OPEN, Open, GF::None),
    v!("surface page",        Write, OwnContext, OPEN, Open, GF::None),
    v!("surface part",        Write, OwnContext, OPEN, Open, GF::None),
    v!("surface pin",         Write, OwnContext, OPEN, Open, GF::None),
    v!("surface record start", Write, OwnContext, OPEN, Open, GF::None),
    v!("surface record stop",  Write, OwnContext, OPEN, Open, GF::None),
    v!("surface show",        Read,  OwnContext, OPEN, Open, GF::None),

    // xr (worker — do not edit kj/xr.rs)
    v!("xr bar",         Write, OwnContext, OPEN, Open, GF::None),
    v!("xr bpm",         Write, OwnContext, OPEN, Open, GF::None),
    v!("xr calm",        Write, OwnContext, OPEN, Open, GF::None),
    v!("xr choices",     Write, OwnContext, OPEN, Open, GF::None),
    v!("xr dist",        Write, OwnContext, OPEN, Open, GF::None),
    v!("xr part",        Write, OwnContext, OPEN, Open, GF::None),
    v!("xr quit",        Write, OwnContext, OPEN, Open, GF::None),
    v!("xr react",       Write, OwnContext, OPEN, Open, GF::None),
    v!("xr rec",         Write, OwnContext, OPEN, Open, GF::None),
    v!("xr recenter",    Write, OwnContext, OPEN, Open, GF::None),
    v!("xr resume",      Write, OwnContext, OPEN, Open, GF::None),
    v!("xr toggle-calm", Write, OwnContext, OPEN, Open, GF::None),
    v!("xr whisper",     Write, OwnContext, OPEN, Open, GF::None),
];

/// Look up a spec by canonical space-joined leaf path.
pub(crate) fn lookup_leaf(canonical_leaf: &str) -> Option<&'static VerbSpec> {
    VERB_MATRIX.iter().find(|spec| spec.leaf == canonical_leaf)
}

/// Resolve an argv (without leading `"kj"`) to its canonical space-joined leaf
/// path using `effect::leaf_path`, which checks `clap` aliases at every depth.
#[cfg(test)]
pub(crate) fn resolve_canonical_leaf(argv: &[String]) -> Option<String> {
    effect::leaf_path(argv).map(|(path, _)| path)
}

/// Resolve an argv (without leading `"kj"`) to `(spec, leaf_matches)` when it
/// parses cleanly and maps to a row in [`VERB_MATRIX`].
pub(crate) fn resolve_parsed_spec(argv: &[String]) -> Option<(&'static VerbSpec, clap::ArgMatches)> {
    let parsed = effect::parser_argv(argv);
    let matches = effect::cached_kj_args_command().try_get_matches_from(&parsed).ok()?;
    let mut path = Vec::new();
    let mut leaf = &matches;
    while let Some((name, below)) = leaf.subcommand() {
        path.push(name.to_string());
        leaf = below;
    }
    let spec = lookup_leaf(&path.join(" "))?;
    Some((spec, leaf.clone()))
}

/// True when `argv` is a quiet read derived directly from [`VERB_MATRIX`]:
/// `effect::classify(argv)` is `Read` and its leaf marks [`GateFastPath::Read`].
pub(crate) fn is_quiet_read(argv: &[String]) -> bool {
    if !matches!(effect::classify(argv), Ok(effect::Effect::Read)) {
        return false;
    }
    let Some((spec, _)) = resolve_parsed_spec(argv) else {
        return false;
    };
    spec.gate_fast_path == GateFastPath::Read
}

/// Evaluate a [`CapExpr`] against an effective [`ContextToolBinding`].
pub(crate) fn eval_cap(expr: &CapExpr, binding: &ContextToolBinding, ctx: CapEvalContext) -> bool {
    match expr {
        CapExpr::Open => true,
        CapExpr::Cap(token) => eval_token(*token, binding, ctx),
        CapExpr::Any(exprs) => exprs.iter().any(|e| eval_cap(e, binding, ctx)),
        CapExpr::All(exprs) => exprs.iter().all(|e| eval_cap(e, binding, ctx)),
        CapExpr::CatalogInertOnly => {
            binding.allows(&Capability::Catalog) && (ctx.for_help || ctx.catalog_inert_edit)
        }
        CapExpr::SubagentOwnSession => ctx.for_help || ctx.subagent_own_session,
    }
}

fn eval_token(token: CapToken, binding: &ContextToolBinding, ctx: CapEvalContext) -> bool {
    match token {
        CapToken::House => binding.allows(&Capability::House),
        CapToken::Supervise => binding.allows(&Capability::Supervise),
        // In help projection, `Supervise` alone opens `drive`/`interrupt` and
        // `context set` visibility; at dispatch time `SuperviseDirectActor` /
        // `SuperviseOwnActor` also pass Ring 1 target checks in the handler.
        CapToken::SuperviseDirectActor | CapToken::SuperviseOwnActor => {
            let _ = ctx;
            binding.allows(&Capability::Supervise)
        }
        CapToken::Drive => binding.allows(&Capability::Drive),
        CapToken::Transport => binding.allows(&Capability::Transport),
        CapToken::Listen => binding.allows(&Capability::Listen),
        CapToken::Render => binding.allows(&Capability::Render),
        CapToken::Cc => binding.allows(&Capability::Cc),
        CapToken::Fork => binding.allows(&Capability::Fork),
        CapToken::Drift => binding.allows(&Capability::Drift),
        CapToken::Catalog => binding.allows(&Capability::Catalog),
        CapToken::ConfigWrite => binding.allows(&Capability::ConfigWrite),
        CapToken::Operator => binding.allows(&Capability::Operator),
        CapToken::System => binding.allows(&Capability::System),
        CapToken::Tool { instance, tool } => {
            if ctx.for_help {
                // Help lists top-level verbs whose read/open leaves are available;
                // a tool-specific write leaf alone does not hide its domain verb.
                binding.allows(&Capability::Tool {
                    instance: InstanceId::new(instance),
                    tool: tool.to_string(),
                })
            } else {
                binding.allows(&Capability::Tool {
                    instance: InstanceId::new(instance),
                    tool: tool.to_string(),
                })
            }
        }
    }
}

/// True when at least one leaf under `top_verb` passes `CapExpr` for `binding`.
pub(crate) fn verb_visible_in_help(top_verb: &str, binding: &ContextToolBinding) -> bool {
    let verb = canonical_top_verb(top_verb);
    let ctx = CapEvalContext { for_help: true, ..CapEvalContext::default() };
    VERB_MATRIX.iter().any(|spec| {
        spec.leaf.split(' ').next() == Some(verb)
            && eval_cap(&spec.capability, binding, ctx)
    })
}

/// Filter `kj help` markdown to show only top-level verbs with at least one
/// leaf visible to `binding` in [`VERB_MATRIX`].
pub(crate) fn filter_help(help: &str, binding: &ContextToolBinding) -> String {
    let mut out = String::with_capacity(help.len());
    let mut group = HelpGroup::default();
    let mut in_commands_section = false;
    let mut in_fence = false;
    let mut dropping = false;
    for line in help.split_inclusive('\n') {
        if line.starts_with("## ") || (in_commands_section && line.starts_with("### ")) {
            group.flush_into(&mut out);
            group.in_group = line.starts_with("### ");
            if line.starts_with("## ") {
                in_commands_section = line.trim_end() == "## Commands";
            }
        }
        if in_commands_section && line.starts_with("```") {
            in_fence = !in_fence;
            dropping = false;
        } else if in_commands_section && in_fence {
            if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
                let verb = line.split_whitespace().next().unwrap_or("");
                dropping = !verb_visible_in_help(verb, binding);
                group.entries += 1;
                group.kept += usize::from(!dropping);
            }
            if dropping {
                continue;
            }
        }
        if group.in_group {
            group.text.push_str(line);
        } else {
            out.push_str(line);
        }
    }
    group.flush_into(&mut out);
    out
}

/// One `### ` group of the command list, held until its end decides whether it stays.
#[derive(Default)]
struct HelpGroup {
    in_group: bool,
    text: String,
    entries: usize,
    kept: usize,
}

impl HelpGroup {
    fn flush_into(&mut self, out: &mut String) {
        if self.entries == 0 || self.kept > 0 {
            out.push_str(&self.text);
        }
        *self = HelpGroup::default();
    }
}

/// Whether `spec` has a Ring 0 person rule that could hold an unprivileged caller.
pub(crate) fn person_rule_can_hold(spec: &VerbSpec) -> bool {
    !matches!(spec.person_rule, PersonRule::Open)
}

/// Format a consistent capability denial naming the missing requirement(s)
/// against `binding` (so `All([House, Operator])` reports `operator` when
/// `House` is already held).
pub(crate) fn missing_cap_label(
    expr: &CapExpr,
    binding: &ContextToolBinding,
    ctx: CapEvalContext,
) -> String {
    match expr {
        CapExpr::All(exprs) => {
            let missing: Vec<String> = exprs
                .iter()
                .filter(|e| !eval_cap(e, binding, ctx))
                .map(|e| missing_cap_label(e, binding, ctx))
                .collect();
            if missing.is_empty() {
                cap_denial_label(expr)
            } else {
                missing.join(" + ")
            }
        }
        other => cap_denial_label(other),
    }
}

/// Format a consistent capability denial naming the missing requirement.
pub(crate) fn cap_denial_label(expr: &CapExpr) -> String {
    match expr {
        CapExpr::Open => String::new(),
        CapExpr::Cap(token) => token_label(*token),
        CapExpr::Any(exprs) => exprs.iter().map(cap_denial_label).collect::<Vec<_>>().join(" or "),
        CapExpr::All(exprs) => exprs.iter().map(cap_denial_label).collect::<Vec<_>>().join(" + "),
        CapExpr::CatalogInertOnly => "catalog (inert flags on an existing non-guardian model)".to_string(),
        CapExpr::SubagentOwnSession => "subagent of your own session".to_string(),
    }
}

fn token_label(token: CapToken) -> String {
    match token {
        CapToken::House => "house".to_string(),
        CapToken::Supervise
        | CapToken::SuperviseDirectActor
        | CapToken::SuperviseOwnActor => "supervise".to_string(),
        CapToken::Drive => "drive".to_string(),
        CapToken::Transport => "transport".to_string(),
        CapToken::Listen => "listen".to_string(),
        CapToken::Render => "render".to_string(),
        CapToken::Cc => "cc".to_string(),
        CapToken::Fork => "fork".to_string(),
        CapToken::Drift => "drift".to_string(),
        CapToken::Catalog => "catalog".to_string(),
        CapToken::ConfigWrite => "config-write".to_string(),
        CapToken::Operator => "operator".to_string(),
        CapToken::System => "system".to_string(),
        CapToken::Tool { instance, tool } => format!("{instance}:{tool}"),
    }
}
