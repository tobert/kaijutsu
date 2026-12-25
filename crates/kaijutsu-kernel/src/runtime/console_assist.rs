//! Console assist: a model turn in a person's private assist context.
//!
//! A person's root console runs no model. Assistance runs in a child of the
//! console, performed by the owner's internal actor (one per owner) and
//! answering to the console, so its reviewer is the person. No path starts a
//! turn there except [`submit`], which a person's deliberate assisted submit
//! reaches carrying a [`HumanOrigin`]; `submit` mints the [`HumanAdmission`]
//! that turn startup checks against the stored assist row
//! ([`assist_refusal`]). Every other way to ask for a turn (a drive, a ping,
//! a fork prompt, a wake, a resume, an rc verb, a plain prompt) refuses
//! before it writes input.
//!
//! The check keys on the performing actor, not on the context, so a fork or
//! a rotation of the assist context performs as the same actor and stays
//! inert.

use kaijutsu_types::{BlockId, BlockKind, ContentType, ContextId, ContextState, PrincipalId, Role, SessionId, Status, TurnId};

use crate::Kernel;
use crate::flows::TurnOrigin;
use crate::kernel_db::{CharacterModelRow, ConsoleDecideError, ConsoleRefusal, ContextRow, KernelDb, ProposalOutcome, ProposalRunState};
use crate::mcp::{ContextToolBinding, InstanceId};
use super::turn_request::{StartupRequest, TurnRequest, queue_startup, report_failure, watch_startup};

/// The one tool instance an assist context is bound to.
pub const ASSIST_INSTANCE: &str = "builtin.console";

/// The one tool on that instance.
pub const PROPOSE_TOOL: &str = "propose";

/// The proposal operation that makes a collaborator context.
pub const OP_CREATE_COLLABORATOR: &str = "create_collaborator";

/// One rc directory whose `create/` scripts were reviewed as inert, with
/// exactly the script names the review covered.
///
/// Inert means a context made from them gets no turn and no prompt, attaches
/// to no beat or transport, drives or pings nothing, runs no network or exec,
/// and gains no grant beyond its shipped binding script. A directory is
/// listed only after someone read every script in its `create/` bucket,
/// following each link into `lib/`, and every script passed.
///
/// The names alone do not carry the review: the content must also be the
/// shipped content ([`reviewed_create_pin`]), since reseed keeps a host's
/// local edits.
pub struct ReviewedTemplate {
    pub rc_dir: &'static str,
    pub create_scripts: &'static [&'static str],
}

/// The rc directories a collaborator may be made from. Everything else is
/// refused, whatever it is called and however it is reached: a character with
/// another rc directory, a retired or renamed template, a directory with a
/// script nobody reviewed.
///
/// `collaborator` is the one entry. Its `create/` bucket is a single script,
/// `S10-binding.kai`, which runs `kj binding allow "builtin.turn:done"`,
/// `kj tool load 'builtin.turn:done'`, then `kj binding allow` for
/// `facade:edit_input` and `facade:submit_input`. That is inert: the bucket
/// starts no turn, sends no prompt, attaches no beat or transport, drives and
/// pings nothing, and runs no network or exec.
///
/// The binding grants two kinds of capability. The model tool surface is
/// `builtin.turn:done` alone: it is the only tool allowed and the only one
/// loaded, and the turn loop acts on `done` only inside a turn. The two
/// facades are RPC gates, not model tools. `Broker::check_facade` consults
/// them for `edit_input` and `submit_input` (and `commit_capture`, which is
/// not granted), so a person's connection can type into and submit the
/// collaborator's compose draft without any operator grant. They are never
/// offered to the model. There is no `shell` or `shell_readonly` facade, and
/// the directory has no `done/` bucket, so a `done` runs no lifecycle. The
/// shipped content is pinned by sha256 in the tests, and no character uses
/// the directory until a collaborator-enabled setup installs a sheet for it.
///
pub const REVIEWED_COLLABORATOR_RC_DIRS: &[ReviewedTemplate] = &[ReviewedTemplate {
    rc_dir: "collaborator",
    create_scripts: &["S10-binding.kai"],
}];

/// Mechanism fixtures: actor with every shipped create script, S50 included,
/// so the tests exercise the allowlist, pin and re-verify paths against a
/// real shipped bucket. Compiled only for this crate's tests and under the
/// `test-util` feature, so the server's integration tests see it; a release
/// build has neither, and nothing at runtime can add to a list.
#[cfg(any(test, feature = "test-util"))]
pub(crate) const TEST_REVIEWED_RC_DIRS: &[ReviewedTemplate] = &[ReviewedTemplate {
    rc_dir: "actor",
    create_scripts: &[
        "S00-stance.kai", "S05-env.kai", "S10-binding.kai", "S11-person-input.kai", "S16-handoff.kai",
        "S18-arrival.kai", "S20-cache.kai", "S25-datetime.kai", "S30-build-cache.kai", "S35-orient.kai",
        "S36-house-rules.kai", "S45-shell-guard.kai", "S46-commit-guard.kai", "S50-council-seats.kai",
    ],
}];

/// The reviewed script names for `rc_dir` in `list`.
fn reviewed_in(list: &[ReviewedTemplate], rc_dir: &str) -> Option<&'static [&'static str]> {
    list.iter().find(|t| t.rc_dir == rc_dir).map(|t| t.create_scripts)
}

fn reviewed_names(rc_dir: &str) -> Option<&'static [&'static str]> {
    let found = reviewed_in(REVIEWED_COLLABORATOR_RC_DIRS, rc_dir);
    #[cfg(any(test, feature = "test-util"))]
    let found = found.or_else(|| reviewed_in(TEST_REVIEWED_RC_DIRS, rc_dir));
    found
}

/// The embedded shipped bodies of `rc_dir`'s create scripts as
/// `(file name, sha256)` in run order. A composed seed (a file whose body is
/// the path of another seed) counts as that seed's body, as it does on disk
/// where it is a link.
fn shipped_create_pin(rc_dir: &str) -> Vec<(String, String)> {
    use sha2::{Digest, Sha256};
    let seeds = crate::seed_scripts::seed_files();
    let known: std::collections::HashSet<String> = seeds.iter().map(|(path, _)| path.clone()).collect();
    let prefix = format!("{}/", kaijutsu_types::paths::rc_dir(rc_dir, crate::rc::VERB_CREATE));
    let mut pin: Vec<(String, String)> = seeds.iter()
        .filter(|(path, _)| path.strip_prefix(&prefix).is_some_and(|name| name.ends_with(".kai") && !name.contains('/')))
        .map(|(path, body)| {
            let mut at = path.clone();
            let mut body: &str = body;
            // A link chain is short; the bound keeps a cyclic seed from looping.
            for _ in 0..4 {
                let Some(target) = crate::seed_scripts::seed_link_target(&at, body, &known) else { break };
                at = crate::seed_scripts::canonical_link_target(&at, &target);
                body = crate::seed_scripts::seed_body(&at).unwrap_or("");
            }
            (path[prefix.len()..].to_string(), format!("{:x}", Sha256::digest(body.as_bytes())))
        })
        .collect();
    pin.sort();
    pin
}

/// Proof that `owner` took a deliberate action in their own console. The RPC
/// layer mints it after checking that the caller holds a User-role key.
pub struct HumanOrigin {
    owner: PrincipalId,
    _p: (),
}

impl HumanOrigin {
    pub fn owner(&self) -> PrincipalId {
        self.owner
    }

    /// Only the RPC layer calls this, and only after it has re-read the
    /// calling key's role and found it `user` and the caller to be `owner`.
    /// Nothing else may mint a `HumanOrigin`: it is what lets a call start a
    /// turn in, or decide a proposal of, `owner`'s assist.
    pub fn from_verified_user_key(owner: PrincipalId) -> Self {
        Self { owner, _p: () }
    }

    #[cfg(test)]
    pub(crate) fn for_test(owner: PrincipalId) -> Self {
        Self { owner, _p: () }
    }
}

/// Proof that a connection's key is a `user` key of `owner` right now. The
/// RPC layer mints it after re-reading the key from the keyring; nothing in
/// the kernel does, so no kj verb, model or tool can hold one.
pub struct OwnerUserKey {
    owner: PrincipalId,
    _p: (),
}

impl OwnerUserKey {
    /// Only the RPC layer calls this, after `auth.db` said the calling key is
    /// a `user` key and its principal is `owner`.
    pub fn from_verified_user_key(owner: PrincipalId) -> Self {
        Self { owner, _p: () }
    }

    pub fn owner(&self) -> PrincipalId {
        self.owner
    }
}

/// On whose behalf a context is read, for [`may_read_context`].
pub enum ReadAs {
    /// A person's `user` key, verified now.
    OwnerUserKey(OwnerUserKey),
    /// The assist turn reading its own context.
    KernelAssist(ContextId),
    /// Reserved seat for scoped, delegated review of held console drifts: a
    /// guardian the owner has handed one review to. No path builds one and
    /// [`may_read_held`] denies it until a delegation exists and an arm there
    /// checks it. It is not a [`ReadAs::OwnerUserKey`], so it reads nothing
    /// else either.
    DelegatedGuardian,
    /// Anyone else: another key, a model, a kj verb.
    Other,
}

/// A read of a private context was refused, or its owner could not be read.
/// Callers word it as they word a context that does not exist, so a refusal
/// tells nothing about whether the context is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRefusal;

impl std::fmt::Display for ReadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("context not found")
    }
}

impl std::error::Error for ReadRefusal {}

/// Whether `ctx`'s content may be read as `as_`. A context that is not
/// private is always readable. A private one, an assist context or a copy of
/// one, reads only for its owner's `user` key or for the assist turn itself.
/// A database error refuses: a context that cannot be classified is not
/// served. The answer comes from the tables on every call.
pub fn may_read_context(db: &KernelDb, ctx: ContextId, as_: &ReadAs) -> Result<(), ReadRefusal> {
    let owner = db.console_private_owner(ctx).map_err(|error| {
        tracing::error!(%ctx, %error, "console assist: could not classify a context for reading, refusing");
        ReadRefusal
    })?;
    let Some(owner) = owner else { return Ok(()) };
    match as_ {
        ReadAs::OwnerUserKey(key) if key.owner == owner => Ok(()),
        ReadAs::KernelAssist(assist) if *assist == ctx => Ok(()),
        _ => Err(ReadRefusal),
    }
}

/// What stands in for the body of a held console drift the reader may not see.
pub const HELD_PLACEHOLDER: &str = "[a drift held for its person's review]";

/// What stands in for a held body where the reader is `kj`, which holds no
/// key: it says where the body can be read.
pub const HELD_KJ_PLACEHOLDER: &str =
    "[a drift held for its person's review; open it in the TUI or app with your user key]";

/// Why `kj` omits a held drift block it was asked for by id.
pub const HELD_KJ_NOTE: &str =
    "that block is a drift held for its person's review; open it in the TUI or app with your user key";

/// Whether `block` could be a held console drift: a drift that is held or
/// excluded. A cheap test on the block alone, so a reader asks the database
/// only about these.
pub fn is_held_candidate(block: &kaijutsu_types::BlockSnapshot) -> bool {
    block.kind == BlockKind::Drift && (block.is_held_drift() || block.excluded)
}

/// Whether `block` of `ctx` is a held console drift whose body is private: a
/// drift that is `Pending` (held, awaiting its person) or one the person
/// dismissed (`Done` and still excluded, in a console). A released drift is
/// `Done` and included and has ordinary visibility.
///
/// A dismissed drift looks the same as a released one an owner later excluded
/// with `kj stage exclude`, so the drift's ask tells them apart: an `allowed`
/// ask ([`KernelDb::drift_block_release`]) means the person released it, and
/// it stays ordinary and can be included again. Any other ending is private,
/// whatever the context is now. A drift no ask records (a legacy row) is
/// private only while its context is a console. A drift is only excluded
/// `Done` outside a console by a person's curation, which stays ordinary. `db` is `None` for a store
/// with no database, which has no consoles; a database error counts as private.
pub fn is_held_private(db: Option<&KernelDb>, ctx: ContextId, block: &kaijutsu_types::BlockSnapshot) -> bool {
    if block.kind != BlockKind::Drift {
        return false;
    }
    if block.is_held_drift() {
        return true;
    }
    if !(block.excluded && block.status == Status::Done) {
        return false;
    }
    let Some(db) = db else { return false };
    // A row means the drift was held, a fact that outlives the console: after
    // rotation, archive or `--no-console` the context is no longer a console
    // but its dismissed drift stays private.
    match db.drift_block_release(&block.id) {
        Ok(Some(released)) => return !released,
        Ok(None) => {}
        Err(error) => {
            tracing::error!(%ctx, %error, "held drift privacy: could not read the drift's ask, withholding");
            return true;
        }
    }
    match db.context_facts(ctx) {
        Ok(facts) if facts.is_root_console || facts.is_console => true,
        Ok(_) => false,
        Err(error) => {
            tracing::error!(%ctx, %error, "held drift privacy: could not classify a context, withholding");
            true
        }
    }
}

/// Whether the body of `block` (of `ctx`) may be read as `as_`. A block that
/// is not a private held drift ([`is_held_private`]) always may. A private one
/// reads only for the verified `user` key of the person who owns the console
/// (the live root at the top of its supervisor chain, as for [`may_input`]); a
/// console with no such person, a legacy model console, reads for nobody. A
/// database error withholds. The answer comes from the tables on every call.
///
/// This is the one predicate for held bodies. The explicit arm for
/// [`ReadAs::DelegatedGuardian`] is where scoped delegated review would be
/// granted; it denies, as do the assist turn and every other reader.
pub fn may_read_held(db: &KernelDb, ctx: ContextId, block: &kaijutsu_types::BlockSnapshot, as_: &ReadAs) -> bool {
    if !is_held_private(Some(db), ctx, block) {
        return true;
    }
    match as_ {
        ReadAs::OwnerUserKey(key) => match db.live_lineage_root(ctx) {
            Ok(Some(owner)) => owner == key.owner,
            Ok(None) => false,
            Err(error) => {
                tracing::error!(%ctx, %error, "held drift privacy: could not walk the lineage, withholding");
                false
            }
        },
        // The model never reads a held body, not even the assist's own.
        ReadAs::KernelAssist(_) => false,
        // Future: a delegation scoped to one review would be checked here.
        ReadAs::DelegatedGuardian => false,
        ReadAs::Other => false,
    }
}

/// Replace the body of `block` with [`HELD_PLACEHOLDER`], keeping its identity,
/// status, exclusion and position so ordering and versions stay coherent.
pub fn withhold_body(block: &mut kaijutsu_types::BlockSnapshot) {
    block.content = HELD_PLACEHOLDER.to_string();
    block.tool_input = None;
    block.stderr = None;
    block.output = None;
}

/// An input call was refused. Callers word it as they word a context that
/// does not exist, so a refusal tells nothing about whether the context is
/// there or who owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputRefusal;

impl std::fmt::Display for InputRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("context not found")
    }
}

impl std::error::Error for InputRefusal {}

/// Whether the person behind `key` may type into `ctx`: edit or submit its
/// draft, prompt it, run a shell in it or author a block into it.
///
/// Only the owner may, and the owner is the live root person at the top of
/// the context's supervisor chain ([`KernelDb::live_lineage_root`]). A supervisor or
/// lead connection does not type into a actor's draft. An assist context and
/// a copy of one take no input here at all: the assisted submit is their only
/// way in. A lineage with no live root (a legacy model console, a retired
/// root, a context that is not there) refuses, and so does anything that
/// cannot be read: a missing ancestor, a supervisor cycle, a database error. The
/// answer comes from the tables on every call.
///
/// The capability checks (`facade:edit_input` and the rest) are a second
/// layer the caller still runs.
pub fn may_input(db: &KernelDb, ctx: ContextId, key: &OwnerUserKey) -> Result<(), InputRefusal> {
    match db.console_private_owner(ctx) {
        Ok(None) => {}
        Ok(Some(_)) => return Err(InputRefusal),
        Err(error) => {
            tracing::error!(%ctx, %error, "input gate: could not classify a context, refusing");
            return Err(InputRefusal);
        }
    }
    match db.live_lineage_root(ctx) {
        Ok(Some(root)) if root == key.owner => Ok(()),
        Ok(_) => Err(InputRefusal),
        Err(error) => {
            tracing::error!(%ctx, %error, "input gate: could not walk the lineage, refusing");
            Err(InputRefusal)
        }
    }
}

/// Proof that `principal` performs `ctx` itself: it is the context's own
/// performer, the context is live, not archived, not performed by a person
/// and not an assist context or a copy of one. Only [`own_seat`] makes one,
/// from the tables, so it cannot be built by hand.
///
/// It needs no key role: any authenticated key of the performing agent holds
/// its seat, subject to every capability, gate and approval check the shell
/// still runs. Limiting it to `specialized-mcp` keys is possible future
/// hardening and is not done now. It is not an
/// [`OwnerUserKey`] and no input path accepts it: it lets a character act in
/// its own seat, never type as a person or speak in another's context.
pub struct OwnSeat {
    principal: PrincipalId,
    ctx: ContextId,
    _p: (),
}

impl OwnSeat {
    pub fn principal(&self) -> PrincipalId {
        self.principal
    }

    pub fn context(&self) -> ContextId {
        self.ctx
    }
}

/// Whether `principal` performs `ctx` itself, and so holds its seat: the
/// context's performer is `principal`, a character that is not a person, and
/// the context is not archived, not an assist context and not a copy of one.
/// The answer comes from the tables on every call. A context that is not
/// there, a database error and a principal that cannot be classified all
/// refuse. The refusal reads as a context that does not exist.
pub fn own_seat(db: &KernelDb, ctx: ContextId, principal: PrincipalId) -> Result<OwnSeat, InputRefusal> {
    let refuse = |what: &str, error: &dyn std::fmt::Display| {
        tracing::error!(%ctx, %error, "own seat: could not {what}, refusing");
        InputRefusal
    };
    match db.console_private_owner(ctx) {
        Ok(None) => {}
        Ok(Some(_)) => return Err(InputRefusal),
        Err(error) => return Err(refuse("classify a context", &error)),
    }
    let row = match db.get_context(ctx) {
        Ok(Some(row)) => row,
        Ok(None) => return Err(InputRefusal),
        Err(error) => return Err(refuse("read a context", &error)),
    };
    if row.archived_at.is_some() || row.performer != Some(principal) {
        return Err(InputRefusal);
    }
    match db.is_person(principal) {
        Ok(false) => Ok(OwnSeat { principal, ctx, _p: () }),
        Ok(true) => Err(InputRefusal),
        Err(error) => Err(refuse("classify a performer", &error)),
    }
}

/// One assisted submit's permission to start one turn: the assist context,
/// its owner and the epoch [`submit`] opened. Turn startup compares all three
/// with the stored assist row, so a stale, foreign or stopped admission
/// refuses. Not `Clone` and not `Copy`, and only this module mints it.
pub(crate) struct HumanAdmission {
    context: ContextId,
    owner: PrincipalId,
    epoch: i64,
    _p: (),
}

impl HumanAdmission {
    fn mint(context: ContextId, owner: PrincipalId, epoch: i64) -> Self {
        Self { context, owner, epoch, _p: () }
    }

    #[cfg(test)]
    pub(crate) fn for_test(context: ContextId, owner: PrincipalId, epoch: i64) -> Self {
        Self::mint(context, owner, epoch)
    }
}

/// The refusal for a turn in an assist context that no assisted submit
/// started.
pub(crate) fn assist_refusal_message(context: ContextId, why: Option<&str>) -> String {
    let suffix = why.map(|why| format!(" ({why})")).unwrap_or_default();
    format!("{context} is a console assist context: only its owner's assisted submit starts a turn there.{suffix}")
}

/// Whether a model turn may start in `context_id`, performed by `performer`.
/// A context that neither an internal actor performs nor the assist table
/// names is not this module's concern. Otherwise the turn needs an admission
/// whose context, owner and epoch match the stored assist row, on an assist
/// that is not stopped, performed by the row's own actor.
pub(crate) fn assist_refusal(
    db: &KernelDb, context_id: ContextId, performer: PrincipalId, human: Option<&HumanAdmission>,
) -> Result<(), String> {
    let read = |what: &str, error: crate::kernel_db::KernelDbError| format!("Could not read the console assist {what}: {error}");
    let internal = db.is_internal_actor(performer).map_err(|e| read("actor", e))?;
    let registered = db.console_assist_for_context(context_id).map_err(|e| read("row", e))?;
    if !internal && registered.is_none() {
        return Ok(());
    }
    let refused = |why: &str| Err(assist_refusal_message(context_id, Some(why)));
    let Some(row) = registered else {
        return refused("the context is not a registered assist context");
    };
    if row.actor != performer {
        return refused("its performer is not the assist actor");
    }
    if row.stopped_at.is_some() {
        return refused("the assist is stopped");
    }
    let Some(human) = human else {
        return Err(assist_refusal_message(context_id, None));
    };
    if human.context != context_id || human.owner != row.owner {
        return refused("the admission is for another context or owner");
    }
    if human.epoch != row.epoch {
        return refused("the admission is for an earlier assist epoch");
    }
    Ok(())
}

/// `Err` when `context` is a console assist context or a copy of one. For a
/// start that carries no admission, and so refuses it before anything queues.
pub(crate) fn assist_hold(kernel: &Kernel, context: ContextId) -> Result<(), String> {
    let db = kernel.kernel_db().lock();
    let Some(performer) = db.get_context(context)
        .map_err(|e| format!("Could not read performer assignment: {e}"))?
        .and_then(|row| row.performer)
    else {
        return Ok(());
    };
    assist_refusal(&db, context, performer, None)
}

/// What an assisted submit started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitReceipt {
    pub assist_ctx: ContextId,
    pub input: BlockId,
    pub epoch: i64,
    pub turn_id: TurnId,
}

/// Serializes `ensure_child` so two callers cannot both make a child.
static CREATE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// The binding every assist context holds: its one instance and nothing else.
pub(crate) fn assist_binding() -> ContextToolBinding {
    ContextToolBinding::with_instances(vec![InstanceId::new(ASSIST_INSTANCE)])
}

/// `owner`'s assist context under their root console, made on first use and
/// returned as it is on every later call. Nothing creates it at startup.
///
/// `model` becomes the actor's character model; the child copies it when it
/// is made. A child that exists keeps its own `model` slot, so a different
/// `model` on a later call changes nothing. The child's rc lifecycle never
/// runs: the actor has no rc directory, and the context is built the way a
/// shadow is, with no `create` verb.
pub fn ensure_child(
    kernel: &Kernel, origin: &HumanOrigin, console_ctx: ContextId, mut model: CharacterModelRow,
) -> Result<ContextId, String> {
    let owner = origin.owner;
    let _create = CREATE.lock();
    let row = {
        let db = kernel.kernel_db().lock();
        if !db.is_live_person(owner).map_err(|e| e.to_string())? {
            return Err(format!("{} is not a live person, so has no console assist", owner.short()));
        }
        if db.root_console(owner).map_err(|e| e.to_string())? != Some(console_ctx) {
            return Err(format!("{console_ctx} is not the root console of {}", owner.short()));
        }
        let console = db.get_context(console_ctx).map_err(|e| e.to_string())?
            .filter(|row| row.archived_at.is_none())
            .ok_or_else(|| format!("console {console_ctx} is not a live context"))?;
        if let Some(existing) = db.console_assist_for_owner(owner).map_err(|e| e.to_string())? {
            if existing.console_ctx != console_ctx {
                return Err(format!("the console assist of {} belongs to console {}", owner.short(), existing.console_ctx));
            }
            return Ok(existing.assist_ctx);
        }
        let actor = db.ensure_internal_actor(owner).map_err(|e| e.to_string())?;
        model.principal_id = actor;
        db.set_character_model(&model).map_err(|e| format!("could not give the assist actor its model: {e}"))?;
        db.settle_authority(actor).map_err(|e| e.to_string())?;
        let label = crate::kj::context::first_free_label(&db, &format!("assist-{}", console.label.clone().unwrap_or_else(|| console_ctx.short())))
            .map_err(|e| e.to_string())?;
        let row = ContextRow {
            context_id: ContextId::new(),
            label: Some(label),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: owner,
            forked_from: Some(console_ctx),
            fork_kind: None,
            archived_at: None,
            workspace_id: console.workspace_id,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        };
        db.in_transaction(|db| {
            crate::kj::context::insert_new_context_rows(
                db, &row,
                crate::kj::context::CharacterPlacement::Start { performer: actor, supervisor: Some(console_ctx) },
            )?;
            db.write_initial_binding(row.context_id, &assist_binding())
        }).map_err(|e| format!("could not make the console assist context: {e}"))?;
        // Registered after the rows commit: the registration opens its own
        // write transaction. A refusal retires the context so none is left
        // that the table does not name.
        if let Err(error) = db.register_console_assist(row.context_id, owner, console_ctx, actor) {
            if let Err(archive) = db.archive_context(row.context_id) {
                tracing::error!(context = %row.context_id, %archive, "console assist: could not archive an unregistered child");
            }
            return Err(format!("could not register the console assist context: {error}"));
        }
        row
    };
    if let Err(error) = kernel.blocks().create_document_in_workspace(
        row.context_id, kaijutsu_types::DocKind::Conversation, None, row.workspace_id,
    ) {
        if let Err(archive) = kernel.kernel_db().lock().archive_context(row.context_id) {
            tracing::error!(context = %row.context_id, %archive, "console assist: could not archive after a document failure");
        }
        return Err(format!("console assist document: {error}"));
    }
    // The binding is only the permission. A request carries the definitions
    // of loaded tools, and nothing else loads them here: no rc create
    // lifecycle runs for the assist context.
    let load = crate::mcp::loaded::load_payload(&InstanceId::new(ASSIST_INSTANCE), vec![PROPOSE_TOOL.to_string()]);
    if let Err(error) = kernel.blocks().insert_notification_block_as(row.context_id, None, &load, "load", None) {
        if let Err(archive) = kernel.kernel_db().lock().archive_context(row.context_id) {
            tracing::error!(context = %row.context_id, %archive, "console assist: could not archive after a load failure");
        }
        return Err(format!("console assist tool load: {error}"));
    }
    if let Err(error) = kernel.drift().write().register(row.context_id, row.label.as_deref(), Some(console_ctx), owner) {
        tracing::error!(context = %row.context_id, %error, "console assist: label not registered");
    }
    Ok(row.context_id)
}

/// Why [`submit`] refused or failed. The first three are refusals made before
/// anything is written; `Busy` is also what a turn that starts between a
/// caller's status read and this call produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    NotConfigured,
    NoModel,
    Busy,
    Other(String),
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("console assist is not configured"),
            Self::NoModel => f.write_str("console assist has no model"),
            Self::Busy => f.write_str("a console assist turn is running; its input does not join it"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SubmitError {}

impl From<String> for SubmitError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// A person's assisted submit: write `text` as the owner's input in the
/// assist context and start exactly one turn there, under a fresh epoch that
/// abandons the earlier epoch's proposals. Refuses, before it writes
/// anything, when the child is missing ("not configured"), has no model, or a
/// turn is running on it; input never joins a running assist turn.
pub async fn submit(
    kernel: &std::sync::Arc<Kernel>, origin: HumanOrigin, console_ctx: ContextId, text: &str,
) -> Result<SubmitReceipt, SubmitError> {
    let owner = origin.owner;
    let child = {
        let db = kernel.kernel_db().lock();
        let Some(row) = db.console_assist_for_owner(owner).map_err(|e| e.to_string())? else {
            return Err(SubmitError::NotConfigured);
        };
        if row.console_ctx != console_ctx {
            return Err(format!("{console_ctx} is not the console of this assist").into());
        }
        if db.get_character_model(row.actor).map_err(|e| e.to_string())?.is_none() {
            return Err(SubmitError::NoModel);
        }
        row.assist_ctx
    };
    // A broker with no database hands back a stored binding with no ceiling,
    // which would leave the assist's clamp off.
    if !kernel.broker().has_db().await {
        return Err("console assist needs the broker's database; its tool binding cannot be clamped without it".to_string().into());
    }
    // The slot, the admission and the lease come before the input, so a
    // refusal leaves no block (`docs/resource-admission.md`, rule 1).
    let slot = kernel.reserve_runtime_slot()?;
    let admission = kernel.admit_context(child)?;
    let lease = {
        let _db = kernel.kernel_db().lock();
        kernel.turns().begin_if_idle(child)
    }.ok_or(SubmitError::Busy)?;
    kernel.client_placement_hold(child)?;
    let epoch = kernel.kernel_db().lock().bump_assist_epoch(child).map_err(|e| e.to_string())?;
    let documents = kernel.blocks();
    let input = documents.insert_block_as(
        child, None, documents.last_block_id(child).as_ref(),
        Role::User, BlockKind::Text, text, Status::Done, ContentType::Plain, Some(owner),
    ).map_err(|error| format!("failed to insert console assist input: {error}"))?;
    let turn_id = lease.id();
    let turn_origin = TurnOrigin::Interactive;
    let request = TurnRequest {
        context_id: child, after_block_id: input, content: String::new(),
        principal_id: owner, continuation_epoch: None, score: None,
    };
    match queue_startup(kernel, StartupRequest {
        admission, lease, request: request.clone(), origin: turn_origin, tool_ctx: None,
        session: SessionId::new(), submit: None, joins_live_turn: false,
        human: Some(HumanAdmission::mint(child, owner, epoch)),
    }, None, slot) {
        Ok(startup) => watch_startup(kernel, turn_id, request, turn_origin, startup),
        Err(error) => {
            tracing::error!(context.id = %child, %error, "console assist input committed; its turn could not be queued");
            report_failure(kernel, turn_id, &request, turn_origin, error.clone());
            return Err(error.into());
        }
    }
    Ok(SubmitReceipt { assist_ctx: child, input, epoch, turn_id })
}

/// The longest label a collaborator proposal may name.
const MAX_LABEL: usize = 48;

/// What `propose` may ask for. The proposal text shown to the owner is built
/// from these checked values only, so the model cannot put prose of its own
/// into it.
///
/// `label` must pass the context label rule, name no live context, and use
/// only ASCII letters, digits, `-`, `_` and `.`, so it cannot carry
/// instructions to the owner. `template` must name a live, non-root,
/// non-internal character whose rc directory is on
/// [`REVIEWED_COLLABORATOR_RC_DIRS`].
pub(crate) fn check_label(db: &KernelDb, label: &str) -> Result<(), String> {
    crate::kernel_db::validate_label(label).map_err(|e| e.to_string())?;
    if label.len() > MAX_LABEL || !label.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!(
            "label '{label}' must be at most {MAX_LABEL} characters of ASCII letters, digits, '-', '_' and '.'"
        ));
    }
    if db.find_context_by_label(label).map_err(|e| e.to_string())?.is_some() {
        return Err(format!("a live context is already labeled '{label}'"));
    }
    Ok(())
}

/// What the kernel resolved a template name to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTemplate {
    pub principal_id: PrincipalId,
    pub rc_dir: String,
}

/// The character `template` names now, if it may be a collaborator's
/// template.
pub(crate) fn resolve_template(db: &KernelDb, template: &str) -> Result<ResolvedTemplate, String> {
    let sheet = db.get_character_by_name(template).map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no character named '{template}'"))?;
    if sheet.retired_at.is_some() {
        return Err(format!("character '{template}' is retired"));
    }
    if sheet.root {
        return Err(format!("character '{template}' is a person's root; a collaborator cannot be performed by one"));
    }
    if db.is_internal_actor(sheet.principal_id).map_err(|e| e.to_string())? {
        return Err(format!("character '{template}' is not selectable"));
    }
    let rc_dir = crate::rc::performer_rc_dir(&sheet).map_err(|e| e.to_string())?;
    if reviewed_names(&rc_dir).is_none() {
        return Err(format!(
            "character '{template}' runs the '{rc_dir}' rc directory, whose create scripts have not been \
             reviewed as inert; a collaborator can be made only from a reviewed template"
        ));
    }
    Ok(ResolvedTemplate { principal_id: sheet.principal_id, rc_dir })
}

/// `(file name, sha256)` of `rc_dir`'s create scripts as they are on disk
/// now, once they are exactly the reviewed ones: the reviewed names, with the
/// shipped content. A script added, removed or edited on the host, under a
/// reviewed name or not, is refused here.
pub(crate) async fn reviewed_create_pin(vfs: &crate::vfs::MountTable, rc_dir: &str) -> Result<Vec<(String, String)>, String> {
    let reviewed = reviewed_names(rc_dir).ok_or_else(|| format!("rc directory '{rc_dir}' is not a reviewed template"))?;
    let on_disk = crate::rc::create_script_pin(vfs, rc_dir).await?;
    let shipped = shipped_create_pin(rc_dir);
    let mut expected: Vec<(String, String)> = Vec::new();
    for name in reviewed {
        let pinned = shipped.iter().find(|(shipped_name, _)| shipped_name == name)
            .ok_or_else(|| format!("reviewed script {rc_dir}/create/{name} has no shipped seed"))?;
        expected.push(pinned.clone());
    }
    expected.sort();
    if on_disk != expected {
        let differs = |a: &[(String, String)], b: &[(String, String)]| {
            a.iter().filter(|x| !b.contains(x)).map(|(name, _)| name.clone()).collect::<std::collections::BTreeSet<_>>()
        };
        let mut names: Vec<String> = differs(&on_disk, &expected).union(&differs(&expected, &on_disk)).cloned().collect();
        names.sort();
        return Err(format!(
            "the create scripts of '{rc_dir}' on this host are not the reviewed shipped ones ({}); \
             a collaborator can be made only from a reviewed template",
            names.join(", ")
        ));
    }
    Ok(on_disk)
}

/// What a proposal pins about its template, resolved by the kernel from the
/// name the model gave: the character's principal, its rc directory and the
/// create scripts that would run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CollaboratorPayload {
    pub label: String,
    pub template: String,
    pub principal_id: PrincipalId,
    pub rc_dir: String,
    /// `(script file name, sha256 of content)` in run order.
    pub scripts: Vec<(String, String)>,
}

/// Check and pin a collaborator proposal. The lock on `db` is never held
/// across the script read; the template is resolved again afterward and must
/// be the same character.
pub(crate) async fn pin_collaborator(
    vfs: &crate::vfs::MountTable, db: &parking_lot::Mutex<KernelDb>, label: &str, template: &str,
) -> Result<CollaboratorPayload, String> {
    let resolved = {
        let db = db.lock();
        check_label(&db, label)?;
        resolve_template(&db, template)?
    };
    let scripts = reviewed_create_pin(vfs, &resolved.rc_dir).await?;
    let again = {
        let db = db.lock();
        check_label(&db, label)?;
        resolve_template(&db, template)?
    };
    if again != resolved {
        return Err(format!("character '{template}' changed while it was checked; propose again"));
    }
    Ok(CollaboratorPayload {
        label: label.to_string(), template: template.to_string(),
        principal_id: resolved.principal_id, rc_dir: resolved.rc_dir, scripts,
    })
}

/// The stored payload `propose` would pin for a collaborator, for tests in
/// other crates that make a proposal without a model turn.
#[cfg(feature = "test-util")]
pub async fn pinned_collaborator_payload_for_test(
    vfs: &crate::vfs::MountTable, db: &parking_lot::Mutex<KernelDb>, label: &str, template: &str,
) -> Result<serde_json::Value, String> {
    let pinned = pin_collaborator(vfs, db, label, template).await?;
    serde_json::to_value(pinned).map_err(|e| e.to_string())
}

/// A person's decision on a proposal, finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecideReceipt {
    pub request_id: String,
    pub allowed: bool,
    /// The context an allowed `create_collaborator` made.
    pub created: Option<ContextId>,
    /// The create lifecycle report `kj context create` read back when the
    /// run did not finish ok (`outcome`, `failed_scripts`, `run_id`); `None`
    /// for a healthy run.
    pub lifecycle: Option<serde_json::Value>,
    /// The rc scripts the new context's create lifecycle ran, in order.
    pub create_scripts: Vec<String>,
    /// Where the proposal's run ended: `done` or `failed` after an allow;
    /// `waiting` after a deny.
    pub run_state: ProposalRunState,
    /// The allow was refused because the template no longer is what the
    /// proposal pinned or what was reviewed; nothing ran.
    pub stale_template: bool,
    /// What the visible result block says.
    pub message: String,
    /// The result block in the assist context.
    pub notice: Option<BlockId>,
}

/// Why a decision did nothing.
#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    #[error("{0}")]
    Refused(ConsoleRefusal),
    /// A turn is running in the assist context. A decision's result block
    /// would land inside it.
    #[error("a turn is still running in the console assist; decide when it ends")]
    TurnRunning,
    #[error("{0}")]
    Fault(String),
}

impl From<ConsoleDecideError> for DecideError {
    fn from(error: ConsoleDecideError) -> Self {
        match error {
            ConsoleDecideError::Refused(refusal) => Self::Refused(refusal),
            ConsoleDecideError::Db(error) => Self::Fault(error.to_string()),
        }
    }
}

/// The owner decides a console proposal. An allow runs the stored operation
/// once, after the decision committed, then records how it ended; both
/// outcomes leave a visible result block in the assist context, authored by
/// the system and never by the model. It starts no turn.
///
/// Refuses while a turn runs in the assist context. A [`HumanOrigin`] is
/// minted at the RPC edge from a person's own call, and no tool in a turn can
/// reach one, so a turn cannot decide its own proposal; this check only
/// keeps the person's decision from landing inside the turn that is still
/// finishing after `propose`.
pub async fn decide(
    kernel: &std::sync::Arc<Kernel>, origin: HumanOrigin, request_id: &str, allow: bool,
) -> Result<DecideReceipt, DecideError> {
    let owner = origin.owner;
    let assist = {
        let db = kernel.kernel_db().lock();
        let proposal = db.console_proposal(request_id).map_err(|e| DecideError::Fault(e.to_string()))?
            .ok_or(DecideError::Refused(ConsoleRefusal::NotAProposal))?;
        db.console_assist_for_context(proposal.assist_ctx).map_err(|e| DecideError::Fault(e.to_string()))?
            .ok_or_else(|| DecideError::Fault(format!("proposal {request_id} names no assist context")))?
    };
    if kernel.turn_in_flight(assist.assist_ctx) {
        return Err(DecideError::TurnRunning);
    }
    let decided = kernel.kernel_db().lock().decide_console_proposal(request_id, owner, allow)?;
    let write_notice = |text: &str| {
        let documents = kernel.blocks();
        documents.insert_block_as(
            assist.assist_ctx, None, documents.last_block_id(assist.assist_ctx).as_ref(),
            Role::System, BlockKind::Text, text, Status::Done, ContentType::Plain, Some(PrincipalId::system()),
        ).map_err(|error| tracing::error!(%request_id, %error, "console assist: could not write the result block")).ok()
    };
    let Some(payload) = decided.payload else {
        let message = format!("Proposal {request_id} was denied; nothing changed.");
        let notice = write_notice(&message);
        return Ok(DecideReceipt {
            request_id: request_id.to_string(), allowed: false, created: None, lifecycle: None, create_scripts: Vec::new(),
            run_state: ProposalRunState::Waiting, stale_template: false, message, notice,
        });
    };
    // The decision is committed and the proposal is `running`; from here
    // every path records how the run ended.
    let ran = match decided.op.as_str() {
        OP_CREATE_COLLABORATOR => create_collaborator(kernel, owner, assist.console_ctx, &payload).await,
        other => Err(CollaboratorError::Failed(format!("unknown proposal operation '{other}'"))),
    };
    let mut stale_template = false;
    let (outcome, run_state, created, lifecycle, message) = match ran {
        Ok((context, lifecycle, report)) => (
            ProposalOutcome::Done, ProposalRunState::Done, Some(context), lifecycle,
            format!("Proposal {request_id} was allowed. {report}"),
        ),
        Err(CollaboratorError::StaleTemplate(why)) => {
            stale_template = true;
            (
                ProposalOutcome::Failed, ProposalRunState::Failed, None, None,
                format!("Proposal {request_id} was allowed, but its template is stale: {why}"),
            )
        }
        Err(CollaboratorError::Failed(error)) => (
            ProposalOutcome::Failed, ProposalRunState::Failed, None, None,
            format!("Proposal {request_id} was allowed, but it failed: {error}"),
        ),
    };
    kernel.kernel_db().lock().finish_console_proposal(request_id, outcome, Some(&message))
        .map_err(|e| DecideError::Fault(format!("{message} (the outcome was not recorded: {e})")))?;
    let notice = write_notice(&message);
    let create_scripts = match created {
        Some(context) => create_scripts_run(&kernel.kernel_db().lock(), context)
            .map_err(|e| DecideError::Fault(format!("{message} (could not read its create lifecycle: {e})")))?,
        None => Vec::new(),
    };
    Ok(DecideReceipt { request_id: request_id.to_string(), allowed: true, created, lifecycle, create_scripts, run_state, stale_template, message, notice })
}

/// The scripts `context`'s newest create lifecycle ran.
fn create_scripts_run(db: &KernelDb, context: ContextId) -> Result<Vec<String>, String> {
    let filter = approval_ledger::rc_runs::RunListFilter {
        context_id: Some(context.as_bytes().to_vec()),
        verb: Some(crate::rc::VERB_CREATE.to_string()),
        since_ms: None,
        limit: 1,
    };
    let (runs, _) = approval_ledger::rc_runs::list_runs_filtered(db.conn_for_ledger(), &filter).map_err(|e| e.to_string())?;
    let Some(run) = runs.into_iter().next() else { return Ok(Vec::new()) };
    let scripts = approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).map_err(|e| e.to_string())?;
    Ok(scripts.into_iter().map(|script| script.path).collect())
}

/// Why an allowed collaborator was not made.
enum CollaboratorError {
    /// The template is not what the proposal pinned or what was reviewed.
    StaleTemplate(String),
    Failed(String),
}

impl From<String> for CollaboratorError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Make the proposed collaborator through `kj context create`, as the owner
/// at their console: the new context is performed by the template, answers to
/// the console, gets no prompt and no turn.
///
/// The proposal pinned the template's character, rc directory and create
/// scripts. They are checked again here, and again inside the create:
///
/// 1. The dispatcher is fetched first, the one await before the checks.
/// 2. The name must still resolve to the pinned principal and rc directory,
///    which must still be reviewed.
/// 3. The create scripts are read (an await) and must equal the pin and the
///    reviewed shipped scripts.
/// 4. `context_create_expecting` refuses before any write if the character
///    changed since step 2's read, and the rc lifecycle compares the scripts
///    it loaded with the pin before it runs the first. The context row is
///    committed by then and several awaits sit between step 3 and the
///    lifecycle's load, so a script changed in that gap is refused by the
///    lifecycle, leaving a committed context that ran no script.
async fn create_collaborator(
    kernel: &Kernel, owner: PrincipalId, console: ContextId, payload: &str,
) -> Result<(ContextId, Option<serde_json::Value>, String), CollaboratorError> {
    let pinned: CollaboratorPayload = serde_json::from_str(payload).map_err(|e| format!("stored payload: {e}"))?;
    let dispatcher = kernel.broker().kj_dispatcher().await.ok_or_else(|| "the kj dispatcher is not registered".to_string())?;
    let stale = CollaboratorError::StaleTemplate;
    {
        let db = kernel.kernel_db().lock();
        check_label(&db, &pinned.label)?;
        let now = resolve_template(&db, &pinned.template).map_err(stale)?;
        if now.principal_id != pinned.principal_id {
            return Err(stale(format!("'{}' now names a different character", pinned.template)));
        }
        if now.rc_dir != pinned.rc_dir {
            return Err(stale(format!("its rc directory changed from '{}' to '{}'", pinned.rc_dir, now.rc_dir)));
        }
    }
    let scripts = reviewed_create_pin(kernel.vfs(), &pinned.rc_dir).await.map_err(stale)?;
    if scripts != pinned.scripts {
        return Err(stale("its create scripts changed since the proposal".to_string()));
    }
    let expected = crate::rc::ExpectedCreate { performer: pinned.principal_id, rc_dir: pinned.rc_dir.clone(), scripts };
    let caller = crate::kj::KjCaller::new(crate::invocation::Invocation::new(owner, Some(console), SessionId::new()));
    match dispatcher.context_create_expecting(
        Some(&pinned.label), None, None, &pinned.template, false, crate::kj::context::ContextConfigArgs::default(),
        None, &caller, Some(&expected),
    ).await {
        crate::kj::KjResult::Ok { message, data, .. } => {
            let data = data.unwrap_or_default();
            let id = data["context_id"].as_str()
                .and_then(|hex| ContextId::parse(hex).ok())
                .ok_or_else(|| format!("kj context create returned no context id: {message}"))?;
            Ok((id, data.get("create_lifecycle").filter(|v| !v.is_null()).cloned(), message))
        }
        crate::kj::KjResult::Err(error) if error.contains(crate::rc::STALE_TEMPLATE) => Err(stale(error)),
        crate::kj::KjResult::Err(error) => Err(CollaboratorError::Failed(error)),
        other => Err(CollaboratorError::Failed(format!("unexpected result: {other:?}"))),
    }
}

/// What a proposal asks for, as the checked values stored with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalOp {
    CreateCollaborator { label: String, template: String },
}

/// An undecided proposal, as its owner is shown it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalView {
    pub request_id: String,
    pub epoch: i64,
    pub op: ProposalOp,
    /// The kernel's description of what an allow does, from the ask row.
    pub effect: String,
    /// How the owner reverses an allow.
    pub undo_hint: String,
}

/// How the last decided proposal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultKind {
    Done,
    Failed,
    Unknown,
    Denied,
}

/// What an owner's console assist is doing now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistState {
    /// No assist context exists for the owner.
    NotConfigured,
    NoModel,
    Idle { model: String },
    Responding { model: String, epoch: i64 },
    AwaitingDecision(ProposalView),
    /// The latest proposal of the current epoch was decided.
    Result { request_id: String, outcome: ResultKind, detail: String },
    /// Stopped; the epoch the stop ended.
    Stopped { epoch: i64 },
}

/// Read `owner`'s assist state for the RPC layer. Read-only: it writes
/// nothing and starts nothing. A stop outranks every other state, then an
/// undecided proposal, then a running turn, then the epoch's last decided
/// proposal.
pub fn status(kernel: &Kernel, owner: PrincipalId, console_ctx: ContextId) -> Result<AssistState, String> {
    let db = kernel.kernel_db().lock();
    let Some(row) = db.console_assist_for_owner(owner).map_err(|e| e.to_string())? else {
        return Ok(AssistState::NotConfigured);
    };
    if row.console_ctx != console_ctx {
        return Ok(AssistState::NotConfigured);
    }
    let Some(model) = db.get_character_model(row.actor).map_err(|e| e.to_string())? else {
        return Ok(AssistState::NoModel);
    };
    let model = model.model;
    if row.stopped_at.is_some() {
        return Ok(AssistState::Stopped { epoch: row.epoch });
    }
    let proposals = db.console_proposals_for_epoch(row.assist_ctx, row.epoch).map_err(|e| e.to_string())?;
    let mut decided = None;
    for proposal in proposals {
        let ask = approval_ledger::ask::get_approval(db.conn_for_ledger(), &proposal.request_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("proposal {} has no ask row", proposal.request_id))?;
        use approval_ledger::types::ApprovalStatus;
        match ask.status {
            ApprovalStatus::Pending | ApprovalStatus::Claimed => {
                let op = match proposal.op.as_str() {
                    OP_CREATE_COLLABORATOR => {
                        #[derive(serde::Deserialize)]
                        struct Stored {
                            label: String,
                            template: String,
                        }
                        let Stored { label, template } = serde_json::from_str(&proposal.payload)
                            .map_err(|e| format!("stored payload of {}: {e}", proposal.request_id))?;
                        ProposalOp::CreateCollaborator { label, template }
                    }
                    other => return Err(format!("proposal {} has unknown operation '{other}'", proposal.request_id)),
                };
                return Ok(AssistState::AwaitingDecision(ProposalView {
                    request_id: proposal.request_id,
                    epoch: proposal.epoch,
                    op,
                    effect: ask.description,
                    undo_hint: "Archive the new context with `kj context archive`; its history stays and `kj context promote` restores it.".to_string(),
                }));
            }
            ApprovalStatus::Denied => {
                decided = Some(AssistState::Result {
                    request_id: proposal.request_id, outcome: ResultKind::Denied,
                    detail: "denied; nothing changed".to_string(),
                });
            }
            ApprovalStatus::Allowed => {
                let outcome = match proposal.run_state {
                    ProposalRunState::Done => ResultKind::Done,
                    ProposalRunState::Failed => ResultKind::Failed,
                    ProposalRunState::Waiting | ProposalRunState::Running | ProposalRunState::Unknown => ResultKind::Unknown,
                };
                decided = Some(AssistState::Result {
                    request_id: proposal.request_id, outcome,
                    detail: proposal.result.unwrap_or_default(),
                });
            }
            // An expired or abandoned proposal never ran and is not a result.
            ApprovalStatus::Expired | ApprovalStatus::Abandoned => {}
        }
    }
    if kernel.turn_in_flight(row.assist_ctx) {
        return Ok(AssistState::Responding { model, epoch: row.epoch });
    }
    Ok(decided.unwrap_or(AssistState::Idle { model }))
}

/// What a stop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopReceipt {
    /// The epoch the stop ended.
    pub epoch: i64,
    /// Ask ids of the proposals the stop abandoned.
    pub abandoned_ask_ids: Vec<String>,
    /// A running assist turn was interrupted.
    pub turn_cancelled: bool,
}

/// The owner stops their console assist: the assist is marked stopped and
/// every undecided proposal is abandoned in one transaction, then any
/// running turn is interrupted. A decision that committed first stands and
/// is not listed; a stop that committed first makes any decision refuse. The
/// next [`submit`] opens a new epoch.
pub fn stop(kernel: &Kernel, origin: HumanOrigin, console_ctx: ContextId) -> Result<StopReceipt, String> {
    let owner = origin.owner;
    let assist_ctx = {
        let db = kernel.kernel_db().lock();
        let row = db.console_assist_for_owner(owner).map_err(|e| e.to_string())?
            .ok_or_else(|| "console assist is not configured".to_string())?;
        if row.console_ctx != console_ctx {
            return Err(format!("{console_ctx} is not the console of this assist"));
        }
        row.assist_ctx
    };
    let (outcome, stopped) = kernel.interrupt_context_reporting_stop(assist_ctx, true, owner)?;
    let stopped = stopped.ok_or_else(|| format!("{assist_ctx} is not a registered assist context"))?;
    Ok(StopReceipt { epoch: stopped.epoch, abandoned_ask_ids: stopped.abandoned, turn_cancelled: outcome.turn_interrupted })
}

#[cfg(test)]
mod tests;
