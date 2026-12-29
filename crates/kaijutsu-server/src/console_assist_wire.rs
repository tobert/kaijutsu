//! Console assist on the wire: the gate every assist call passes and the
//! builders for its typed results.
//!
//! The gate is the only place a [`HumanOrigin`] is minted. It re-reads the
//! calling key's role from `auth.db` on every call and never caches it, so a
//! demotion or a rebind takes effect on a session that is already open. A
//! missing keyring, a connection with no key, a database error and a key
//! whose principal no longer matches the connection all refuse.

use kaijutsu_kernel::Kernel;
use kaijutsu_kernel::kj::effect::SeatBootstrap;
use kaijutsu_kernel::kernel_db::{ConsoleRefusal, ProposalRunState};
use kaijutsu_kernel::runtime::console_assist::{
    AssistState, DecideError, DecideReceipt, HumanOrigin, InputRefusal, OwnerUserKey, ProposalOp, ReadAs, ReadRefusal, ResultKind,
    StopReceipt,
};
use kaijutsu_kernel::vfs::ConfigWrites;
use kaijutsu_types::{ContextId, PrincipalId};

use crate::auth_db::KeyRole;
use crate::console_capnp::{
    ConsoleAssistRefusal as Refusal, ConsoleProposalOutcome, console_assist_decide_result, console_assist_state,
    console_assist_stop_result, console_assist_submit_result,
};
use crate::rpc::ConnectionState;

/// Why a call is refused before it reaches the kernel.
pub(crate) type Refused = Refusal;

/// What a read needs to know about the connection behind it, copied out of
/// [`ConnectionState`] so a feed that outlives the RPC call can ask again at
/// each delivery. It holds the key's fingerprint and the keyring, never a
/// role: the role is read from `auth.db` on every question.
#[derive(Clone)]
pub(crate) struct Reader {
    principal: PrincipalId,
    fingerprint: Option<String>,
    keyring: Option<std::sync::Arc<parking_lot::Mutex<crate::auth_db::AuthDb>>>,
}

impl Reader {
    pub(crate) fn of(conn: &ConnectionState) -> Self {
        Self {
            principal: conn.principal,
            fingerprint: conn.key_fingerprint.clone(),
            keyring: conn.keyring.clone(),
        }
    }

    /// A reader for a connection that has no [`ConnectionState`] (SFTP).
    pub(crate) fn new(
        principal: PrincipalId,
        fingerprint: Option<String>,
        keyring: Option<std::sync::Arc<parking_lot::Mutex<crate::auth_db::AuthDb>>>,
    ) -> Self {
        Self { principal, fingerprint, keyring }
    }

    /// What this connection may change under `/config`
    /// (`kaijutsu_kernel::vfs::config_writes`): its character's reach, except
    /// that a person writes there only with their `user` key. Another key
    /// bound to a person (a bridge's `specialized-mcp` key) writes no tree.
    pub(crate) fn config_writes(&self, kernel: &Kernel) -> ConfigWrites {
        let (writes, name) = {
            let db = kernel.kernel_db().lock();
            let name = db.get_character(self.principal).ok().flatten().map(|sheet| sheet.name);
            (db.config_writes_for(self.principal), name)
        };
        if writes == ConfigWrites::Open && self.verified_user().is_err() {
            return ConfigWrites::Unusable {
                name: name.unwrap_or_else(|| self.principal.to_string()),
                reason: "this connection's key is not the person's user key".to_string(),
            };
        }
        writes
    }

    /// The person behind this connection, if its key is a `user` key now.
    fn verified_user(&self) -> Result<PrincipalId, Refused> {
        let (Some(fingerprint), Some(keyring)) = (self.fingerprint.as_deref(), self.keyring.as_ref()) else {
            return Err(Refusal::NotUserKey);
        };
        match keyring.lock().role_for(fingerprint) {
            Ok(Some((principal, KeyRole::User))) if principal == self.principal => Ok(principal),
            Ok(_) => Err(Refusal::NotUserKey),
            Err(error) => {
                log::error!("console assist: could not read the key role, refusing: {error}");
                Err(Refusal::NotUserKey)
            }
        }
    }

    /// The person this connection's key is enrolled to work for, as of this call:
    /// the key has a live enrollment, is still bound to this connection's
    /// character, and the keyring is readable. Nothing is cached, so a
    /// revocation, a removal or a rebind shows on the next question.
    pub(crate) fn enrolled_owner(&self) -> Option<PrincipalId> {
        let (fingerprint, keyring) = (self.fingerprint.as_deref()?, self.keyring.as_ref()?);
        match keyring.lock().enrolled_owner(fingerprint, self.principal) {
            Ok(owner) => owner,
            Err(error) => {
                log::error!("seat bootstrap: could not read the enrollment, refusing: {error}");
                None
            }
        }
    }

    /// Whether this connection's key is a `user` key of the person who owns
    /// the private contexts it asks about, as of this call.
    pub(crate) fn is_user_key(&self) -> bool {
        self.verified_user().is_ok()
    }

    /// Whether this connection's key currently holds `KeyRole::Audio` in `auth.db`.
    pub(crate) fn is_audio_key(&self) -> bool {
        let (Some(fingerprint), Some(keyring)) = (self.fingerprint.as_deref(), self.keyring.as_ref()) else {
            return false;
        };
        matches!(
            keyring.lock().role_for(fingerprint),
            Ok(Some((principal, KeyRole::Audio))) if principal == self.principal
        )
    }

    /// The connection's authenticated principal ID.
    pub(crate) fn principal(&self) -> PrincipalId {
        self.principal
    }

    /// Whether this connection's SSH key currently satisfies `kaijutsu-control`
    /// live standing: a live `KeyRole::User` key bound to `self.principal`, or
    /// a live `KeyRole::Agent` / `KeyRole::Device` key bound to `self.principal`
    /// with a live enrollment in `agent_enrollments`. Never admits `KeyRole::Unknown`.
    pub(crate) fn has_live_control_standing(&self) -> bool {
        let (Some(fingerprint), Some(keyring)) = (self.fingerprint.as_deref(), self.keyring.as_ref()) else {
            return false;
        };
        let db = keyring.lock();
        match db.role_for(fingerprint) {
            Ok(Some((principal, KeyRole::User))) if principal == self.principal => true,
            Ok(Some((principal, KeyRole::Agent | KeyRole::Device))) if principal == self.principal => {
                matches!(db.enrolled_owner(fingerprint, self.principal), Ok(Some(_)))
            }
            _ => false,
        }
    }

    /// Like [`Self::has_live_control_standing`], and also admits a live root
    /// person's own `KeyRole::Device` key (e.g. a phone running `kaijutsu-notify`
    /// that reads concealed asks without `user` decision powers).
    pub(crate) fn has_live_control_standing_with_db(&self, kernel_db: &kaijutsu_kernel::kernel_db::KernelDb) -> bool {
        if self.has_live_control_standing() {
            return true;
        }
        let (Some(fingerprint), Some(keyring)) = (self.fingerprint.as_deref(), self.keyring.as_ref()) else {
            return false;
        };
        let is_own_device = matches!(
            keyring.lock().role_for(fingerprint),
            Ok(Some((principal, KeyRole::Device))) if principal == self.principal
        );
        is_own_device && matches!(kernel_db.is_live_person(self.principal), Ok(true))
    }

    /// Whether this connection's SSH key is still present in `auth.db` and
    /// bound to this connection's principal (any role).
    pub(crate) fn binding_is_current(&self) -> bool {
        let (Some(fingerprint), Some(keyring)) = (self.fingerprint.as_deref(), self.keyring.as_ref()) else {
            return false;
        };
        match keyring.lock().role_for(fingerprint) {
            Ok(Some((principal, _))) => principal == self.principal,
            Ok(None) => false,
            Err(error) => {
                log::error!("auth: could not verify live key binding, refusing: {error}");
                false
            }
        }
    }

    /// Like [`Self::binding_is_current`], but allows synthetic in-process
    /// test connections that carry neither a keyring nor a key fingerprint.
    pub(crate) fn binding_is_current_if_keyring(&self) -> bool {
        if self.keyring.is_none() && self.fingerprint.is_none() {
            return true;
        }
        self.binding_is_current()
    }

    /// May this connection read `ctx` now? Every read RPC and every feed
    /// delivery asks this. A revoked or rebound key is refused even on
    /// non-private contexts; a private one reads only for its owner's `user`
    /// key, which is re-read here so a demotion, rebind, or removal takes
    /// effect on the next question.
    pub(crate) fn may_read(&self, kernel: &Kernel, ctx: ContextId) -> Result<(), ReadRefusal> {
        if !self.binding_is_current_if_keyring() {
            return Err(ReadRefusal);
        }
        if kernel.may_read_context(ctx, &ReadAs::Other).is_ok() {
            return Ok(());
        }
        match self.verified_user() {
            Ok(principal) => kernel.may_read_context(
                ctx, &ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(principal)),
            ),
            Err(_) => Err(ReadRefusal),
        }
    }
}

impl Reader {
    /// On whose behalf this connection reads a held console drift: the
    /// person's `user` key when it is one now, anyone else otherwise. The role
    /// is re-read on every call.
    pub(crate) fn read_as(&self) -> ReadAs {
        match self.verified_user() {
            Ok(principal) => ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(principal)),
            Err(_) => ReadAs::Other,
        }
    }

    /// Replace the body of each held console drift in `blocks` of `ctx` this
    /// connection may not read with a placeholder: a pending one and a
    /// rejected one alike. The keyring is asked only when a block could be one.
    pub(crate) fn conceal_blocks(&self, kernel: &Kernel, ctx: ContextId, blocks: &mut [kaijutsu_types::BlockSnapshot]) {
        if blocks.iter().any(kaijutsu_kernel::runtime::console_assist::is_held_candidate) {
            kernel.withhold_held_bodies(ctx, blocks, &self.read_as());
        }
    }

    /// Conceal held console-drift bodies, private refusal asks, and all asks
    /// belonging to another owner's isolated context.
    pub(crate) fn conceal_asks(&self, kernel: &Kernel, asks: &mut [kaijutsu_types::AskSummary]) {
        let as_ = self.read_as();
        for ask in asks.iter_mut() {
            kernel.conceal_ask_body(ask, &as_);
        }
    }

    /// Conceal both summary and detail fields on `getAsk` (including
    /// `decided_by`, `reassignments`, `label`, `exec_source`, `cwd`, and `env`
    /// on concealed private refusal asks and any ask in another owner's
    /// isolated context), plus held console-drift bodies.
    pub(crate) fn conceal_ask_detail(&self, kernel: &Kernel, detail: &mut kaijutsu_types::AskDetail) {
        let as_ = self.read_as();
        kaijutsu_kernel::ledger_view::conceal_ask_detail(&kernel.kernel_db().lock(), detail, &as_);
        if detail.summary.context_id.is_some()
            && detail.summary.origin == kaijutsu_types::AskOrigin::Drift
        {
            kernel.conceal_ask_body(&mut detail.summary, &as_);
        }
    }

    /// `flow` as this connection may read it, or `None` when it carries
    /// nothing withheld. A change feed and the firehose call this for each
    /// event at delivery, so a role change takes effect on an open feed.
    pub(crate) fn concealed_flow(
        &self, kernel: &Kernel, flow: &kaijutsu_kernel::flows::BlockFlow,
    ) -> Option<kaijutsu_kernel::flows::BlockFlow> {
        use kaijutsu_kernel::flows::BlockFlow;
        use kaijutsu_kernel::runtime::console_assist::{is_held_candidate, withhold_body, HELD_PLACEHOLDER};
        match flow {
            BlockFlow::Inserted { context_id, block, after_id, version, source } if is_held_candidate(block) => {
                if kernel.may_read_held(*context_id, block, &self.read_as()) {
                    return None;
                }
                let mut hidden = (**block).clone();
                withhold_body(&mut hidden);
                Some(BlockFlow::Inserted {
                    context_id: *context_id, block: std::sync::Arc::new(hidden), after_id: *after_id,
                    version: *version, source: *source,
                })
            }
            // A rewrite carries the whole text. A held drift is never rewritten
            // by its own path, but a tool could edit it.
            BlockFlow::TextReplaced { context_id, block_id, version, source, .. } => {
                let held = kernel.blocks().get_block_snapshot(*context_id, block_id).ok().flatten()
                    .filter(kaijutsu_kernel::runtime::console_assist::is_held_candidate)?;
                if kernel.may_read_held(*context_id, &held, &self.read_as()) {
                    return None;
                }
                Some(BlockFlow::TextReplaced {
                    context_id: *context_id, block_id: *block_id, content: HELD_PLACEHOLDER.into(),
                    version: *version, source: *source,
                })
            }
            // Text appended to, or output set on, a held drift. The store
            // refuses both for such a block, so none arrive today; a suffix
            // would carry body text, so one that did is emptied.
            BlockFlow::TextAppended { context_id, block_id, version, source, .. } => {
                self.held_block_not_readable(kernel, *context_id, block_id)?;
                Some(BlockFlow::TextAppended {
                    context_id: *context_id, block_id: *block_id, suffix: "".into(), version: *version, source: *source,
                })
            }
            BlockFlow::OutputChanged { context_id, block_id, version, source, .. } => {
                self.held_block_not_readable(kernel, *context_id, block_id)?;
                Some(BlockFlow::OutputChanged {
                    context_id: *context_id, block_id: *block_id, output: None, version: *version, source: *source,
                })
            }
            _ => None,
        }
    }

    /// `Some(())` when `block_id` of `ctx` is a held console drift this
    /// connection may not read, `None` when it may or the block is not one.
    fn held_block_not_readable(&self, kernel: &Kernel, ctx: ContextId, block_id: &kaijutsu_types::BlockId) -> Option<()> {
        let held = kernel.blocks().get_block_snapshot(ctx, block_id).ok().flatten()
            .filter(kaijutsu_kernel::runtime::console_assist::is_held_candidate)?;
        (!kernel.may_read_held(ctx, &held, &self.read_as())).then_some(())
    }

    /// The private and isolated contexts this connection may not read: every
    /// assist context, copy of one, and isolated context except those of the
    /// person whose `user` key this is. Listings and the search index drop
    /// these before they rank, count or quote anything. A database error is an
    /// error, never an empty set.
    pub(crate) fn hidden_contexts(&self, kernel: &Kernel) -> Result<std::collections::HashSet<ContextId>, ReadRefusal> {
        // Read `auth.db` before locking `kernel_db` to preserve lock ordering.
        let me = self.verified_user().ok();
        let db = kernel.kernel_db().lock();
        let private = db.console_private_contexts().map_err(|error| {
            log::error!("console assist: could not list private contexts, refusing: {error}");
            ReadRefusal
        })?;
        let isolated = db.isolated_contexts().map_err(|error| {
            log::error!("isolated context: could not list isolated contexts, refusing: {error}");
            ReadRefusal
        })?;
        Ok(private
            .into_iter()
            .chain(isolated)
            .filter(|(_, owner)| Some(*owner) != me)
            .map(|(ctx, _)| ctx)
            .collect())
    }
}

/// The person behind this connection, if its key is a `user` key now.
fn verified_user(conn: &ConnectionState) -> Result<PrincipalId, Refused> {
    Reader::of(conn).verified_user()
}

/// Gate a call that types into, prompts, runs a shell in or authors a block
/// into `ctx`: the connection's key must be a `user` key of the person who
/// owns `ctx` (the live root at the top of its supervisor chain), as of this call.
/// It runs before the capability check, which still runs after it. A refusal
/// reads as a context that is not there.
pub(crate) fn gate_input(conn: &ConnectionState, kernel: &Kernel, ctx: ContextId) -> Result<(), InputRefusal> {
    let principal = verified_user(conn).map_err(|_| InputRefusal)?;
    kernel.may_input(ctx, &OwnerUserKey::from_verified_user_key(principal))
}

/// Gate a shell run in `ctx`: the owner's `user` key ([`gate_input`]), or the
/// connection's own seat, where it is the context's performer. The seat needs
/// no owner key and gives nothing else: it is not an [`OwnerUserKey`], so
/// editing, submitting, prompting and authoring never accept it. The shell's
/// own capability, gate and approval checks still run after this.
pub(crate) fn gate_shell(conn: &ConnectionState, kernel: &Kernel, ctx: ContextId) -> Result<(), InputRefusal> {
    if !Reader::of(conn).binding_is_current_if_keyring() {
        return Err(InputRefusal);
    }
    gate_input(conn, kernel, ctx).or_else(|_| kernel.own_seat(ctx, conn.principal).map(|_| ()))
}

/// Gate the verbs that make or end an agent's own seat, for an agent key an
/// operator enrolled to work for a person: the connection's key has a live
/// enrollment naming that person, `ctx` is that person's root console, and
/// `argv` is one of [`seat_bootstrap`]'s verbs about the caller's own
/// character. Ending a seat also needs the target to be the caller's own seat
/// under that person. This grants no role, no root authority and nothing a
/// shell, a draft, a prompt or a block author needs; the kernel's own
/// capability, gate and approval checks still run after it. Every check is read
/// again on each call, and every failure is the same refusal.
pub(crate) fn gate_seat_bootstrap(
    conn: &ConnectionState, kernel: &Kernel, ctx: ContextId, argv: &[String],
) -> Result<(), InputRefusal> {
    let owner = Reader::of(conn).enrolled_owner().ok_or(InputRefusal)?;
    let own_character = {
        let db = kernel.kernel_db().lock();
        let agent = db.get_character(conn.principal).ok().flatten().filter(|row| !row.root && row.retired_at.is_none()).ok_or(InputRefusal)?;
        let person = db.get_character(owner).ok().flatten().filter(|row| row.root && row.retired_at.is_none()).ok_or(InputRefusal)?;
        if db.root_console(person.principal_id).ok().flatten() != Some(ctx) {
            return Err(InputRefusal);
        }
        agent.name
    };
    match kaijutsu_kernel::kj::effect::seat_bootstrap(argv, &own_character).ok_or(InputRefusal)? {
        SeatBootstrap::SessionAttach | SeatBootstrap::ContextCreate | SeatBootstrap::CharacterShow | SeatBootstrap::SessionRead => Ok(()),
        SeatBootstrap::ContextArchive { target } => {
            let target = ContextId::parse(&target).map_err(|_| InputRefusal)?;
            kernel.own_seat(target, conn.principal)?;
            match kernel.kernel_db().lock().live_lineage_root(target) {
                Ok(Some(root)) if root == owner => Ok(()),
                _ => Err(InputRefusal),
            }
        }
    }
}

/// Gate an `authorBlock` that names a session identity as the author, which a
/// hook mirror or sidecar does for the agent session it mirrors: allowed for
/// the context's own seat, or for the owning person's verified `user` key
/// while that connection actively drives `ctx` through a `driver/<ctx>` peer,
/// and only for an id of the session shape, so the mirror never speaks as a
/// person, a character or the kernel.
pub(crate) fn gate_session_mirror(
    conn: &ConnectionState, kernel: &Kernel, ctx: ContextId, author: PrincipalId,
) -> Result<(), InputRefusal> {
    if !author.is_agent_session_shaped() {
        return Err(InputRefusal);
    }
    kernel.own_seat(ctx, conn.principal).map(|_| ()).or_else(|_| {
        if kernel.sidecars().is_attached_driver_principal(ctx, conn.principal) {
            gate_input(conn, kernel, ctx)
        } else {
            Err(InputRefusal)
        }
    })
}

/// [`gate_input`]'s refusal as the structured refusal a result carries.
pub(crate) fn input_refusal() -> kaijutsu_types::Refusal {
    kaijutsu_types::Refusal {
        kind: kaijutsu_types::RefusalKind::Denied,
        reason: InputRefusal.to_string(),
        subject: String::new(),
        ask: None,
        remedy: None,
    }
}

/// Gate a call about `console`: a `user` key whose principal owns it.
pub(crate) fn gate_console(
    conn: &ConnectionState, kernel: &Kernel, console: ContextId,
) -> Result<(PrincipalId, HumanOrigin), Refused> {
    let principal = verified_user(conn)?;
    match kernel.kernel_db().lock().root_console(principal) {
        Ok(Some(owned)) if owned == console => {}
        Ok(_) => return Err(Refusal::NotOwner),
        Err(error) => {
            log::error!("console assist: could not read the console owner, refusing: {error}");
            return Err(Refusal::NotOwner);
        }
    }
    Ok((principal, HumanOrigin::from_verified_user_key(principal)))
}

/// Gate a decision on `ask_id`: a `user` key whose principal owns the assist
/// the proposal belongs to. An id that names no proposal is `notAProposal`,
/// said only to a caller that passed the role check.
pub(crate) fn gate_proposal(
    conn: &ConnectionState, kernel: &Kernel, ask_id: &str,
) -> Result<HumanOrigin, Refused> {
    let principal = verified_user(conn)?;
    let db = kernel.kernel_db().lock();
    let proposal = db.console_proposal(ask_id).map_err(|error| {
        log::error!("console assist: could not read the proposal, refusing: {error}");
        Refusal::NotAProposal
    })?;
    let Some(proposal) = proposal else { return Err(Refusal::NotAProposal) };
    match db.console_assist_for_context(proposal.assist_ctx) {
        Ok(Some(row)) if row.owner == principal => Ok(HumanOrigin::from_verified_user_key(principal)),
        Ok(_) => Err(Refusal::NotOwner),
        Err(error) => {
            log::error!("console assist: could not read the assist, refusing: {error}");
            Err(Refusal::NotOwner)
        }
    }
}

pub(crate) fn refusal_of(refusal: &ConsoleRefusal) -> Refusal {
    match refusal {
        ConsoleRefusal::NotAProposal => Refusal::NotAProposal,
        ConsoleRefusal::NotOwner => Refusal::NotOwner,
        // A stop or a newer epoch settled these without the owner; the owner's
        // decision is late, not a repeat of one already made.
        ConsoleRefusal::AlreadyDecided(status) if matches!(status.as_str(), "abandoned" | "expired") => Refusal::Stale,
        ConsoleRefusal::AlreadyDecided(_) => Refusal::AlreadyDecided,
        ConsoleRefusal::Stopped => Refusal::Stopped,
        ConsoleRefusal::StaleEpoch { .. } => Refusal::Stale,
        ConsoleRefusal::DigestMismatch => Refusal::DigestMismatch,
    }
}

/// A refusal of a decision: `Ok` to refuse it on the wire, `Err` for a fault.
pub(crate) fn decide_refusal(error: DecideError) -> Result<Refusal, String> {
    match error {
        DecideError::Refused(refusal) => Ok(refusal_of(&refusal)),
        DecideError::TurnRunning => Ok(Refusal::Busy),
        DecideError::Fault(message) => Err(message),
    }
}

fn outcome_of(kind: ResultKind) -> ConsoleProposalOutcome {
    match kind {
        ResultKind::Done => ConsoleProposalOutcome::Done,
        ResultKind::Failed => ConsoleProposalOutcome::Failed,
        ResultKind::Unknown => ConsoleProposalOutcome::Unknown,
        ResultKind::Denied => ConsoleProposalOutcome::Denied,
    }
}

/// Epochs start at 1 and only grow, so a negative one is not a state.
fn epoch(epoch: i64) -> u64 {
    u64::try_from(epoch).unwrap_or(0)
}

pub(crate) fn set_state(mut out: console_assist_state::Builder<'_>, state: &AssistState) {
    match state {
        AssistState::NotConfigured => out.set_unavailable(Refusal::NotConfigured),
        AssistState::NoModel => out.set_unavailable(Refusal::NoModel),
        AssistState::Idle { model } => out.set_idle(model),
        AssistState::Responding { model, epoch: e } => {
            let mut responding = out.init_responding();
            responding.set_model(model);
            responding.set_epoch(epoch(*e));
        }
        AssistState::AwaitingDecision(view) => {
            let mut proposal = out.init_awaiting_decision();
            proposal.set_ask_id(&view.request_id);
            proposal.set_epoch(epoch(view.epoch));
            proposal.set_effect(&view.effect);
            proposal.set_undo_hint(&view.undo_hint);
            match &view.op {
                ProposalOp::CreateCollaborator { label, template } => {
                    let mut op = proposal.init_create_collaborator();
                    op.set_label(label);
                    op.set_template(template);
                }
            }
        }
        AssistState::Result { request_id, outcome, detail } => {
            let mut result = out.init_result();
            result.set_ask_id(request_id);
            result.set_outcome(outcome_of(*outcome));
            result.set_detail(detail);
        }
        AssistState::Stopped { epoch: e } => out.set_stopped(epoch(*e)),
    }
}

/// A status refusal is the `unavailable` variant of the state.
pub(crate) fn set_state_refused(mut out: console_assist_state::Builder<'_>, refusal: Refusal) {
    out.set_unavailable(refusal);
}

pub(crate) fn set_submitted(mut out: console_assist_submit_result::Builder<'_>, assist_ctx: ContextId, e: i64) {
    let mut ok = out.reborrow().init_ok();
    ok.set_assist_ctx(assist_ctx.as_bytes());
    ok.set_epoch(epoch(e));
}

pub(crate) fn set_submit_refused(mut out: console_assist_submit_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

pub(crate) fn set_decided(mut out: console_assist_decide_result::Builder<'_>, receipt: &DecideReceipt) {
    let mut ok = out.reborrow().init_ok();
    ok.set_ask_id(&receipt.request_id);
    ok.set_allowed(receipt.allowed);
    ok.set_outcome(match (receipt.allowed, receipt.run_state) {
        (false, _) => ConsoleProposalOutcome::Denied,
        (true, ProposalRunState::Done) => ConsoleProposalOutcome::Done,
        (true, ProposalRunState::Failed) => ConsoleProposalOutcome::Failed,
        (true, _) => ConsoleProposalOutcome::Unknown,
    });
    ok.set_detail(&receipt.message);
    if let Some(created) = receipt.created {
        ok.set_created_ctx(created.as_bytes());
    }
}

pub(crate) fn set_decide_refused(mut out: console_assist_decide_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

pub(crate) fn set_stopped(mut out: console_assist_stop_result::Builder<'_>, receipt: &StopReceipt) {
    let mut ok = out.reborrow().init_ok();
    ok.set_epoch(epoch(receipt.epoch));
    ok.set_turn_cancelled(receipt.turn_cancelled);
    let mut ids = ok.init_abandoned_ask_ids(receipt.abandoned_ask_ids.len() as u32);
    for (i, id) in receipt.abandoned_ask_ids.iter().enumerate() {
        ids.set(i as u32, id);
    }
}

pub(crate) fn set_stop_refused(mut out: console_assist_stop_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_db::AuthDb;
    use kaijutsu_kernel::runtime::context_engine::session_context_map;
    use russh::keys::ssh_key::HashAlg;
    use std::sync::Arc;

    /// A proposal a stop or a newer epoch settled is stale for the owner; one
    /// the owner decided is already decided.
    #[test]
    fn a_decision_on_a_proposal_settled_without_the_owner_is_stale() {
        for status in ["abandoned", "expired"] {
            assert_eq!(refusal_of(&ConsoleRefusal::AlreadyDecided(status.into())), Refusal::Stale, "{status}");
        }
        for status in ["allowed", "denied"] {
            assert_eq!(refusal_of(&ConsoleRefusal::AlreadyDecided(status.into())), Refusal::AlreadyDecided, "{status}");
        }
    }

    /// The connection a key's holder would have, with `keyring` attached.
    fn connection(
        principal: PrincipalId, fingerprint: Option<String>, keyring: Option<Arc<parking_lot::Mutex<AuthDb>>>,
    ) -> ConnectionState {
        let mut conn = ConnectionState::new(principal, fingerprint, session_context_map());
        conn.keyring = keyring;
        conn
    }

    fn bound(role: KeyRole) -> (PrincipalId, String, Arc<parking_lot::Mutex<AuthDb>>) {
        let db = AuthDb::temporary().unwrap();
        let key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let principal = PrincipalId::new();
        let fingerprint = db.add_key(principal, key.public_key(), None).unwrap();
        assert_eq!(fingerprint, key.public_key().fingerprint(HashAlg::Sha256).to_string());
        db.set_key_role(&fingerprint, role).unwrap();
        (principal, fingerprint, Arc::new(parking_lot::Mutex::new(db)))
    }

    #[test]
    fn only_a_user_key_whose_principal_matches_the_connection_passes() {
        let (principal, fingerprint, keyring) = bound(KeyRole::User);
        let conn = connection(principal, Some(fingerprint.clone()), Some(keyring.clone()));
        assert_eq!(verified_user(&conn), Ok(principal));
        // The role is read each time: a demotion shows on the same connection.
        keyring.lock().set_key_role(&fingerprint, KeyRole::Agent).unwrap();
        assert_eq!(verified_user(&conn), Err(Refusal::NotUserKey));
        keyring.lock().set_key_role(&fingerprint, KeyRole::User).unwrap();
        assert_eq!(verified_user(&conn), Ok(principal));
        // A connection whose principal is not the key's now (a rebind) fails closed.
        let other = connection(PrincipalId::new(), Some(fingerprint.clone()), Some(keyring.clone()));
        assert_eq!(verified_user(&other), Err(Refusal::NotUserKey));
        // A key the keyring has dropped is refused.
        keyring.lock().remove_key(&fingerprint).unwrap();
        assert_eq!(verified_user(&conn), Err(Refusal::NotUserKey));
    }

    #[test]
    fn no_key_or_no_keyring_fails_closed() {
        let (principal, fingerprint, keyring) = bound(KeyRole::User);
        assert_eq!(verified_user(&connection(principal, None, Some(keyring.clone()))), Err(Refusal::NotUserKey));
        assert_eq!(verified_user(&connection(principal, Some(fingerprint), None)), Err(Refusal::NotUserKey));
    }

    #[tokio::test]
    async fn isolated_non_refusal_ask_is_concealed_from_non_owners() {
        use kaijutsu_types::{AskDetail, AskOrigin, AskStatus, AskSummary};
        let kernel = Kernel::new_ephemeral("iso-non-refusal-conceal").await;
        let owner = PrincipalId::new();
        let stranger = PrincipalId::new();
        let iso = ContextId::new();
        kernel.blocks().create_document(iso, kaijutsu_kernel::DocumentKind::Conversation, None).unwrap();
        {
            let db = kernel.kernel_db().lock();
            let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
            db.insert_context(&kaijutsu_kernel::kernel_db::ContextRow {
                context_id: iso,
                label: Some("isolated-vault".into()),
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 0,
                created_by: owner,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                concluded_at: None,
                workspace_id: Some(ws),
                preset_id: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None,
                supervisor_ctx: None,
                persona: None,
                board_id: None,
            }).unwrap();
            db.set_context_isolated(iso, owner).unwrap();
        }
        let make_detail = || AskDetail {
            summary: AskSummary {
                request_id: "ask-iso".into(),
                context_id: Some(iso),
                origin: AskOrigin::ShellGate,
                status: AskStatus::Pending,
                description: "top-secret-shell-ask".into(),
                statements: vec!["cat /secret".into()],
                requester: None,
                performer: None,
                reviewer: None,
                lineage_root: None,
                tool_call_block_id: None,
                created_at_ms: 0,
                decided_at_ms: None,
                has_exec_source: true,
            },
            instance: Some("builtin.shell".into()),
            tool: Some("shell".into()),
            hook_id: None,
            label: Some("secret-label".into()),
            exec_source: Some("cat /secret".into()),
            cwd: Some("/secret".into()),
            env: vec![],
            decision: None,
            redeemed_at_ms: None,
            reassignments: vec![],
            publication_abandoned: None,
        };

        let (_, fp, keyring) = bound(KeyRole::Unknown);
        let reader = Reader::of(&connection(stranger, Some(fp), Some(keyring)));

        let mut summary = make_detail().summary;
        kernel.conceal_ask_body(&mut summary, &reader.read_as());
        assert_eq!(summary.context_id, None, "kernel.conceal_ask_body leaked isolated ShellGate ask");
        assert!(!summary.description.contains("top-secret"));

        let mut list = vec![make_detail().summary];
        reader.conceal_asks(&kernel, &mut list);
        assert_eq!(list[0].context_id, None, "Reader::conceal_asks leaked isolated ShellGate ask");
        assert!(!list[0].description.contains("top-secret"));

        let mut detail = make_detail();
        reader.conceal_ask_detail(&kernel, &mut detail);
        assert_eq!(detail.summary.context_id, None, "Reader::conceal_ask_detail leaked isolated ShellGate ask");
        assert_eq!(detail.exec_source, None);
        assert_eq!(detail.cwd, None);
        assert_eq!(detail.label, None);
    }
}
