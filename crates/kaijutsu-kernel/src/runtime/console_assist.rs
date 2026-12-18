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
use crate::kernel_db::{CharacterModelRow, ContextRow, KernelDb};
use crate::mcp::{ContextToolBinding, InstanceId};
use super::turn_request::{StartupRequest, TurnRequest, queue_startup, report_failure, watch_startup};

/// The one tool instance an assist context is bound to.
pub const ASSIST_INSTANCE: &str = "builtin.console";

/// Proof that `owner` took a deliberate action in their own console. The RPC
/// layer will mint it after checking that the caller holds a User-role key;
/// nothing outside this module and its tests can build one yet.
pub struct HumanOrigin {
    owner: PrincipalId,
    _p: (),
}

impl HumanOrigin {
    pub fn owner(&self) -> PrincipalId {
        self.owner
    }

    #[cfg(test)]
    pub(crate) fn for_test(owner: PrincipalId) -> Self {
        Self { owner, _p: () }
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
            performer: None, senpai_ctx: None, persona: None, board_id: None,
        };
        db.in_transaction(|db| {
            crate::kj::context::insert_new_context_rows(
                db, &row,
                crate::kj::context::CharacterPlacement::Start { performer: actor, senpai: Some(console_ctx) },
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
    if let Err(error) = kernel.drift().write().register(row.context_id, row.label.as_deref(), Some(console_ctx), owner) {
        tracing::error!(context = %row.context_id, %error, "console assist: label not registered");
    }
    Ok(row.context_id)
}

/// A person's assisted submit: write `text` as the owner's input in the
/// assist context and start exactly one turn there, under a fresh epoch that
/// abandons the earlier epoch's proposals. Refuses, before it writes
/// anything, when the child is missing ("not configured"), has no model, or a
/// turn is running on it; input never joins a running assist turn.
pub async fn submit(
    kernel: &std::sync::Arc<Kernel>, origin: HumanOrigin, console_ctx: ContextId, text: &str,
) -> Result<SubmitReceipt, String> {
    let owner = origin.owner;
    let child = {
        let db = kernel.kernel_db().lock();
        let Some(row) = db.console_assist_for_owner(owner).map_err(|e| e.to_string())? else {
            return Err("console assist is not configured".to_string());
        };
        if row.console_ctx != console_ctx {
            return Err(format!("{console_ctx} is not the console of this assist"));
        }
        if db.get_character_model(row.actor).map_err(|e| e.to_string())?.is_none() {
            return Err("console assist has no model".to_string());
        }
        row.assist_ctx
    };
    // The slot, the admission and the lease come before the input, so a
    // refusal leaves no block (`docs/resource-admission.md`, rule 1).
    let slot = kernel.reserve_runtime_slot()?;
    let admission = kernel.admit_context(child)?;
    let lease = {
        let _db = kernel.kernel_db().lock();
        kernel.turns().begin_if_idle(child)
    }.ok_or_else(|| "a console assist turn is running; its input does not join it".to_string())?;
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
            return Err(error);
        }
    }
    Ok(SubmitReceipt { assist_ctx: child, input, epoch, turn_id })
}

#[cfg(test)]
mod tests;
