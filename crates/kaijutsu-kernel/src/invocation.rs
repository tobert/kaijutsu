//! `Invocation` — who asked for a piece of work, who performs it, and what it
//! is for. One value, copied whole at every hand-off (tool dispatch, the MCP
//! broker, `kj`, the shell crossing), so a new field is added once. No
//! thread-locals (D-12).

use std::collections::HashMap;

use kaijutsu_types::{BlockId, ContextId, PrincipalId, Refusal, RefusalKind, SessionId, TurnId};
use kaish_kernel::ast::Value;
use serde::{Deserialize, Serialize};

use crate::runtime::context_shell::ShellIdentity;

/// Which console-only `kj` verbs a shell transport may reach. The transport
/// restriction is independent of verb, capability, and approval checks.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ConsoleVerbScope {
    Unrestricted,
    Ui,
    OwnRootDraft(ContextId),
}

/// Default remaining cross-kernel hop budget for a new invocation.
pub const DEFAULT_HOP_BUDGET: u32 = 4;
/// Upper bound on active-wait and pending-ask cycle chains accepted from peers.
pub const MAX_CAUSAL_CHAIN_LEN: usize = 64;

/// Serializable causal-budget claim carried across peer boundaries
/// (`_meta["io.kaijutsu.v1.causal"]`).
///
/// Incoming peer claims are untrusted: they may tighten a local budget or add
/// cycle-detection markers, never raise local ceilings or grant authority.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCausalClaim {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hop_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_epoch_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visited_waiting_turns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_ask_chain: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_kernel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_kernel_id: Option<String>,
}

fn push_unique_bounded(vec: &mut Vec<String>, item: String) -> Result<(), Refusal> {
    let trimmed = item.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if vec.iter().any(|existing| existing.eq_ignore_ascii_case(trimmed)) {
        return Ok(());
    }
    if vec.len() >= MAX_CAUSAL_CHAIN_LEN {
        return Err(Refusal {
            kind: RefusalKind::Denied,
            reason: format!(
                "causal chain length limit exceeded (max {MAX_CAUSAL_CHAIN_LEN} entries)"
            ),
            subject: trimmed.to_string(),
            ask: None,
            remedy: Some("break the cross-kernel chain or start a fresh turn".into()),
        });
    }
    vec.push(trimmed.to_string());
    Ok(())
}

/// The shell variable carrying the rc recursion depth.
pub const RC_DEPTH_VAR: &str = "KJ_RC_DEPTH";
/// The shell variable naming the turn a command runs in; unset outside one.
pub const TURN_VAR: &str = "KJ_TURN";
/// The shell variable carrying serialized cross-kernel causal budgets (tighten-only).
pub const CAUSAL_VAR: &str = "KJ_CAUSAL";
/// The variables [`Invocation::shell_vars`] owns. A context's durable exports
/// share the scope [`Invocation::from_shell`] reads, so they may not use these.
pub const SHELL_VARS: [&str; 3] = [RC_DEPTH_VAR, TURN_VAR, CAUSAL_VAR];

/// W3C trace context (§5.2, D-23). Thin wrapper around the traceparent +
/// tracestate pair produced by `kaijutsu_telemetry::inject_trace_context()`.
///
/// `traceparent` is required when populated; `tracestate` may be empty.
/// `empty()` yields a detached context (no remote parent), equivalent to a
/// freshly-rooted span.
#[derive(Clone, Debug, Default)]
pub struct TraceContext {
    pub traceparent: String,
    pub tracestate: String,
}

impl TraceContext {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Capture the W3C context from the currently-active tracing span.
    pub fn from_current_span() -> Self {
        let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
        Self {
            traceparent,
            tracestate,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.traceparent.is_empty()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BoundTurn {
    context: ContextId,
    actor: PrincipalId,
    turn: TurnId,
    epoch: i64,
    caller: (PrincipalId, SessionId),
}

/// Kernel-owned proof that a command came from a real, bound foreground model
/// shell. It captures the complete tuple at handoff; no shell variable, copied
/// invocation, or other context can construct or widen it.
#[derive(Clone, Debug)]
pub(crate) struct ShellOrigin {
    pub(crate) delivery: Option<std::sync::Arc<crate::kj::drift::ActorPlan>>,
    context: ContextId,
    actor: PrincipalId,
    reviewer: Option<PrincipalId>,
    principal: PrincipalId,
    session: SessionId,
    turn: TurnId,
    epoch: i64,
    tool_call: Option<BlockId>,
}

impl ShellOrigin {
    /// Every field the kernel bound at handoff must still match. A script can
    /// clear or change `KJ_TURN` and switch contexts, but cannot forge this.
    fn matches(&self, inv: &Invocation) -> bool {
        inv.context_id == Some(self.context)
            && inv.actor_id == self.actor
            && inv.reviewer_id == self.reviewer
            && inv.principal_id == self.principal
            && inv.session_id == self.session
            && inv.turn == Some(self.turn)
            && inv.tool_call.is_none_or(|call| self.tool_call == Some(call))
    }
}

/// Execution-start deadline for a foreground shell tool call, shared between
/// the watchdog that cancels the call and `kj wait` inside it. The cell is
/// empty until execution starts; a background call never fills it.
pub(crate) type ShellDeadlineCell = std::sync::Arc<std::sync::OnceLock<tokio::time::Instant>>;

#[derive(Clone, Debug)]
pub struct Invocation {
    /// Authenticated requester: attribution and the redemption identity,
    /// never authorization (D-22).
    pub principal_id: PrincipalId,
    /// Character performing the work, independent of its requester.
    pub actor_id: PrincipalId,
    /// Character delegated to review this actor's work.
    pub reviewer_id: Option<PrincipalId>,
    /// The context the work is for. `None` when it is for none: a
    /// broker-internal call, or a shell that has joined no context.
    pub context_id: Option<ContextId>,
    pub session_id: SessionId,
    /// The model's ToolCall block this work answers. An ask it raises
    /// records it.
    pub tool_call: Option<BlockId>,
    /// The turn this work is part of; `None` outside a turn (a person's own
    /// shell, an rc lifecycle, a broker-internal call). Work a turn started
    /// in the background keeps its turn after the turn ends.
    pub turn: Option<TurnId>,
    /// Pinned by the model stream, never reconstructed from shell variables.
    /// A copied invocation for another context or performer cannot use it.
    pub(crate) continuation: Option<BoundTurn>,
    /// Kernel-only proof that this invocation is a command run inside a real
    /// model shell. Separate from `continuation`: it never grants
    /// `issuing_epoch()`, approval resume, or wake authority.
    pub(crate) shell_origin: Option<ShellOrigin>,
    pub trace: TraceContext,
    /// Recursion depth from rc lifecycle dispatch (capped at `MAX_RC_DEPTH`
    /// in `rc/mod.rs`).
    pub rc_depth: u8,
    /// When this command runs inside a kernel shell call with a finite outer
    /// timeout, the instant that call's harness will cancel it. `kj wait`
    /// ends its own wait just before this, so a wait that exhausts the shell
    /// budget returns its status instead of being killed. Never derived from
    /// shell variables.
    pub(crate) shell_deadline: Option<tokio::time::Instant>,
    /// Set by the shell adapter, never by source or peer claims.
    pub(crate) console_verb_scope: ConsoleVerbScope,
    /// Remaining cross-kernel hops (default [`DEFAULT_HOP_BUDGET`] = 4).
    /// Decremented on every peer crossing; incoming remote claims may lower
    /// this ceiling, never raise it.
    pub hop_budget: u32,
    /// Optional cumulative token budget enforced before admitting peer work.
    /// Incoming remote claims may tighten this cap, never raise or clear it.
    pub token_budget: Option<u64>,
    /// Optional wall-clock deadline (Unix epoch milliseconds) enforced before
    /// admitting peer work. Incoming remote claims may move it earlier, never later.
    pub deadline_epoch_ms: Option<u64>,
    /// Active waiting turn or context keys already blocked along this call
    /// chain, used to break cross-kernel wait cycles without blocking
    /// intentional bounded `A -> B -> A` round trips.
    pub visited_waiting_turns: Vec<String>,
    /// Open approval ask keys along this call chain, used to refuse mutual
    /// cross-kernel approval deadlocks immediately with `RefusalKind::Denied`.
    pub pending_ask_chain: Vec<String>,
    /// Earliest kernel id that originated this cross-kernel chain, if any.
    pub origin_kernel_id: Option<String>,
    /// Immediate target peer kernel id for an outbound crossing, if any.
    pub peer_kernel_id: Option<String>,
}

impl Invocation {
    /// The requester performs its own work, unreviewed, outside any trace.
    pub fn new(principal_id: PrincipalId, context_id: Option<ContextId>, session_id: SessionId) -> Self {
        Self {
            principal_id,
            actor_id: principal_id,
            reviewer_id: None,
            context_id,
            session_id,
            tool_call: None,
            turn: None,
            continuation: None,
            shell_origin: None,
            trace: TraceContext::empty(),
            rc_depth: 0,
            shell_deadline: None,
            console_verb_scope: ConsoleVerbScope::Unrestricted,
            hop_budget: DEFAULT_HOP_BUDGET,
            token_budget: None,
            deadline_epoch_ms: None,
            visited_waiting_turns: Vec::new(),
            pending_ask_chain: Vec::new(),
            origin_kernel_id: None,
            peer_kernel_id: None,
        }
    }

    /// Snapshot this invocation's causal loop-safety fields for outbound peer metadata.
    pub fn to_peer_claim(&self) -> PeerCausalClaim {
        PeerCausalClaim {
            hop_budget: Some(self.hop_budget),
            token_budget: self.token_budget,
            deadline_epoch_ms: self.deadline_epoch_ms,
            visited_waiting_turns: self.visited_waiting_turns.clone(),
            pending_ask_chain: self.pending_ask_chain.clone(),
            origin_kernel_id: self.origin_kernel_id.clone(),
            peer_kernel_id: self.peer_kernel_id.clone(),
        }
    }

    /// Tighten local causal budgets and merge cycle-detection sets from an
    /// untrusted peer claim. Remote claims can only lower budgets or move
    /// deadlines earlier — never raise a local ceiling or overwrite the local
    /// `peer_kernel_id`. Fails closed with `RefusalKind::Denied` if a causal
    /// chain exceeds [`MAX_CAUSAL_CHAIN_LEN`].
    pub fn tighten_from_peer_claim(&mut self, claim: &PeerCausalClaim) -> Result<(), Refusal> {
        if let Some(remote_hops) = claim.hop_budget {
            self.hop_budget = self.hop_budget.min(remote_hops);
        }
        if let Some(remote_tokens) = claim.token_budget {
            self.token_budget = Some(
                self.token_budget
                    .map_or(remote_tokens, |local| local.min(remote_tokens)),
            );
        }
        if let Some(remote_deadline) = claim.deadline_epoch_ms {
            self.deadline_epoch_ms = Some(
                self.deadline_epoch_ms
                    .map_or(remote_deadline, |local| local.min(remote_deadline)),
            );
        }
        for key in &claim.visited_waiting_turns {
            push_unique_bounded(&mut self.visited_waiting_turns, key.clone())?;
        }
        for key in &claim.pending_ask_chain {
            push_unique_bounded(&mut self.pending_ask_chain, key.clone())?;
        }
        if self.origin_kernel_id.is_none()
            && let Some(origin) = claim.origin_kernel_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            self.origin_kernel_id = Some(origin.to_string());
        }
        Ok(())
    }

    /// Record an active waiting turn/context key on this invocation.
    pub fn record_waiting_turn(&mut self, key: impl Into<String>) -> Result<(), Refusal> {
        push_unique_bounded(&mut self.visited_waiting_turns, key.into())
    }

    /// Record an open approval ask key on this invocation.
    pub fn record_pending_ask(&mut self, key: impl Into<String>) -> Result<(), Refusal> {
        push_unique_bounded(&mut self.pending_ask_chain, key.into())
    }

    /// Admit or refuse a cross-kernel peer crossing from `local_kernel_id` to
    /// `peer_kernel_id`.
    ///
    /// Enforces, in order:
    /// 1. Non-empty `local_kernel_id` and `peer_kernel_id` (fail closed).
    /// 2. 0-hop self-peering refusal (`peer_kernel_id == local_kernel_id`,
    ///    case-insensitive) before spending a hop or opening a peer turn.
    /// 3. Active waiting turn cycle detection against `visited_waiting_turns`.
    /// 4. Wall-clock `deadline_epoch_ms` expiry.
    /// 5. Optional `token_budget` cap.
    /// 6. Non-zero `hop_budget`.
    ///
    /// Intentional bounded `A -> B -> A` round trips succeed whenever the target
    /// is not currently deadlocked on the same active waiting turn and budgets
    /// remain above zero.
    pub fn check_peer_crossing(
        &self,
        local_kernel_id: &str,
        peer_kernel_id: &str,
        now_epoch_ms: u64,
        requested_tokens: Option<u64>,
        active_waiting_key: Option<&str>,
    ) -> Result<Self, Refusal> {
        let local = local_kernel_id.trim();
        let peer = peer_kernel_id.trim();
        if local.is_empty() || peer.is_empty() {
            return Err(Refusal {
                kind: RefusalKind::Denied,
                reason: "cross-kernel crossing refused: local_kernel_id and peer_kernel_id must both be non-empty".into(),
                subject: format!("peer:{peer}"),
                ask: None,
                remedy: Some("ensure both local and target peer kernel identities are bound".into()),
            });
        }
        if peer.eq_ignore_ascii_case(local) {
            return Err(Refusal {
                kind: RefusalKind::Denied,
                reason: format!(
                    "0-hop self-peering refused: peer kernel '{peer}' matches local kernel '{local}'"
                ),
                subject: format!("peer:{peer}"),
                ask: None,
                remedy: Some("configure the peer link with a distinct target kernel".into()),
            });
        }
        if let Some(wait_key) = active_waiting_key.map(str::trim).filter(|s| !s.is_empty())
            && self
                .visited_waiting_turns
                .iter()
                .any(|k| k.eq_ignore_ascii_case(wait_key))
        {
            return Err(Refusal {
                kind: RefusalKind::Denied,
                reason: format!(
                    "cross-kernel waiting-turn cycle detected on '{wait_key}'"
                ),
                subject: wait_key.to_string(),
                ask: None,
                remedy: Some("break the active wait dependency before peering back".into()),
            });
        }
        if let Some(deadline) = self.deadline_epoch_ms
            && now_epoch_ms >= deadline
        {
            return Err(Refusal {
                kind: RefusalKind::Denied,
                reason: format!(
                    "cross-kernel deadline expired (now {now_epoch_ms} ms >= deadline {deadline} ms)"
                ),
                subject: format!("peer:{peer}"),
                ask: None,
                remedy: Some("start a fresh bounded turn with a new deadline".into()),
            });
        }
        if let Some(cap) = self.token_budget {
            if cap == 0 {
                return Err(Refusal {
                    kind: RefusalKind::Denied,
                    reason: "cross-kernel token budget exhausted (token_budget=0)".into(),
                    subject: format!("peer:{peer}"),
                    ask: None,
                    remedy: Some("increase or reset the local token budget for a new turn".into()),
                });
            }
            if let Some(need) = requested_tokens
                && need > cap
            {
                return Err(Refusal {
                    kind: RefusalKind::Denied,
                    reason: format!(
                        "cross-kernel token budget exceeded (requested {need} > remaining {cap})"
                    ),
                    subject: format!("peer:{peer}"),
                    ask: None,
                    remedy: Some("reduce request size or start a fresh bounded turn".into()),
                });
            }
        }
        if self.hop_budget == 0 {
            return Err(Refusal {
                kind: RefusalKind::Denied,
                reason: "cross-kernel hop budget exhausted (hop_budget=0)".into(),
                subject: format!("peer:{peer}"),
                ask: None,
                remedy: Some("start a fresh turn or raise the local hop budget ceiling".into()),
            });
        }

        let mut next = self.clone();
        next.hop_budget = self.hop_budget - 1;
        if let (Some(cap), Some(need)) = (next.token_budget, requested_tokens) {
            next.token_budget = Some(cap.saturating_sub(need));
        }
        if next.origin_kernel_id.is_none() {
            next.origin_kernel_id = Some(local.to_string());
        }
        next.peer_kernel_id = Some(peer.to_string());
        if let Some(wait_key) = active_waiting_key.map(str::trim).filter(|s| !s.is_empty()) {
            next.record_waiting_turn(wait_key)?;
        }
        Ok(next)
    }

    /// Refuse immediately with `RefusalKind::Denied` when any local context,
    /// turn, or open ask key already appears in `pending_ask_chain` or
    /// `visited_waiting_turns` (case-insensitive), preventing mutual
    /// cross-kernel approval deadlocks.
    pub fn check_approval_cycle(&self, local_keys: &[String]) -> Result<(), Refusal> {
        for key in local_keys {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                continue;
            }
            if self
                .pending_ask_chain
                .iter()
                .any(|k| k.eq_ignore_ascii_case(trimmed))
            {
                return Err(Refusal {
                    kind: RefusalKind::Denied,
                    reason: format!(
                        "cross-kernel approval cycle detected on '{trimmed}' (already in pending_ask_chain)"
                    ),
                    subject: trimmed.to_string(),
                    ask: None,
                    remedy: Some("resolve the upstream ask locally instead of escalating in a loop".into()),
                });
            }
            if self
                .visited_waiting_turns
                .iter()
                .any(|k| k.eq_ignore_ascii_case(trimmed))
            {
                return Err(Refusal {
                    kind: RefusalKind::Denied,
                    reason: format!(
                        "cross-kernel approval cycle detected on '{trimmed}' (already in visited_waiting_turns)"
                    ),
                    subject: trimmed.to_string(),
                    ask: None,
                    remedy: Some("resolve the active waiting turn before requesting approval back".into()),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn with_console_verb_scope(mut self, scope: ConsoleVerbScope) -> Self {
        self.console_verb_scope = scope;
        self
    }

    /// A Console draft can claim its input and reach console-only verbs
    /// only while this session still stands for the original root console.
    pub(crate) fn has_live_console_draft_standing(&self, kernel: &crate::Kernel) -> bool {
        let ConsoleVerbScope::OwnRootDraft(root) = self.console_verb_scope else { return false };
        self.context_id == Some(root) && self.actor_id == self.principal_id
            && kernel.session_holds_user_key(self.session_id)
            && matches!(kernel.kernel_db().lock().owns_live_root_console(self.principal_id, root), Ok(true))
    }

    /// Attach the enclosing shell call's kill deadline. Only the real shell
    /// builder supplies one; it is not read back from shell variables.
    pub(crate) fn with_shell_deadline(mut self, deadline: Option<tokio::time::Instant>) -> Self {
        self.shell_deadline = deadline;
        self
    }

    pub(crate) fn bind_turn(&mut self, turn: TurnId, epoch: Option<i64>) {
        self.turn = Some(turn);
        self.continuation = self.context_id.zip(epoch).map(|(context, epoch)| BoundTurn {
            context, actor: self.actor_id, turn, epoch,
            caller: (self.principal_id, self.session_id),
        });
    }

    pub(crate) fn issuing_epoch(&self) -> Option<i64> {
        let BoundTurn { context, actor, turn, epoch, .. } = self.continuation?;
        (self.context_id == Some(context) && self.actor_id == actor && self.turn == Some(turn)).then_some(epoch)
    }

    // Caller attribution is stricter than continuation matching. These extra
    // checks belong only to the preview, never to approval or wake policy.
    pub(crate) fn request_origin(&self) -> Option<(ContextId, TurnId, i64)> {
        if let Some(bound) = self.continuation {
            let epoch = self.issuing_epoch()?;
            return (bound.caller == (self.principal_id, self.session_id))
                .then_some((bound.context, bound.turn, epoch));
        }
        {
            if let Some(origin) = &self.shell_origin {
                return origin.matches(self).then_some((origin.context, origin.turn, origin.epoch));
            }
        }
        None
    }

    /// Capture the kernel-owned origin of a real model tool call for handoff
    /// to the model shell. `None` outside a bound model request; never derived
    /// from shell variables.
    pub(crate) fn bound_shell_origin(&self) -> Option<ShellOrigin> {
        self.continuation?;
        let (context, turn, epoch) = self.request_origin()?;
        let call = self.tool_call?;
        if call.context_id != context { return None; }
        Some(ShellOrigin {
            delivery: None,
            context,
            actor: self.actor_id,
            reviewer: self.reviewer_id,
            principal: self.principal_id,
            session: self.session_id,
            turn,
            epoch,
            tool_call: self.tool_call,
        })
    }

    /// Attach a shell origin received from the kernel shell builder. A tuple
    /// that does not match this rebuilt invocation is dropped, not repaired.
    pub(crate) fn with_shell_origin(mut self, origin: Option<ShellOrigin>) -> Self {
        self.shell_origin = origin.filter(|origin| origin.matches(&self));
        self
    }

    /// The turn whose foreground model shell is running this command.
    /// A bound model request alone does not prove how its shell was invoked.
    pub(crate) fn foreground_shell_turn(&self) -> Option<(ContextId, TurnId)> {
        let origin = self.shell_origin.as_ref()?;
        origin.matches(self).then_some((origin.context, origin.turn))
    }

    /// The ToolCall block pinned on the original model request, if any.
    pub(crate) fn request_origin_tool_call(&self) -> Option<BlockId> {
        self.request_origin()?;
        match &self.shell_origin {
            Some(origin) => origin.tool_call,
            None => self.tool_call,
        }
    }

    pub fn with_actor(mut self, actor_id: PrincipalId, reviewer_id: Option<PrincipalId>) -> Self {
        self.actor_id = actor_id;
        self.reviewer_id = reviewer_id;
        self
    }

    pub fn with_trace(mut self, trace: TraceContext) -> Self {
        self.trace = trace;
        self
    }

    /// What a kaish command carries of this invocation, as variables for
    /// `ExecuteOptions.vars`. The shell holds its identity and joined
    /// context itself; these are the per-command facts it does not.
    /// [`Self::from_shell`] reads them back.
    pub fn shell_vars(&self) -> HashMap<String, Value> {
        let mut vars = HashMap::from([(RC_DEPTH_VAR.to_string(), Value::String(self.rc_depth.to_string()))]);
        if let Some(turn) = self.turn {
            vars.insert(TURN_VAR.to_string(), Value::String(turn.to_string()));
        }
        let has_causal = self.hop_budget < DEFAULT_HOP_BUDGET
            || self.token_budget.is_some()
            || self.deadline_epoch_ms.is_some()
            || !self.visited_waiting_turns.is_empty()
            || !self.pending_ask_chain.is_empty()
            || self.origin_kernel_id.is_some();
        if has_causal
            && let Ok(encoded) = serde_json::to_string(&self.to_peer_claim())
        {
            vars.insert(CAUSAL_VAR.to_string(), Value::String(encoded));
        }
        vars
    }

    /// The invocation a command runs under, on the far side of the shell:
    /// the shell's identity, the context it has joined, and what
    /// [`Self::shell_vars`] carried. A script can set any variable, so these
    /// carry attribution, never permission (`KjCaller::privileged` never
    /// comes from here). A variable that is set but does not parse is an
    /// error, not a default: reading a clobbered depth as 0 would disable the
    /// rc recursion guard.
    pub fn from_shell(
        identity: &ShellIdentity,
        context_id: Option<ContextId>,
        var: impl Fn(&str) -> Option<Value>,
    ) -> Result<Self, String> {
        let mut inv = Self::new(identity.requester, context_id, identity.session)
            .with_actor(identity.performer, identity.reviewer);
        if let Some(value) = var(RC_DEPTH_VAR) {
            let raw = kaish_kernel::interpreter::value_to_string(&value);
            inv.rc_depth = raw.trim().parse::<u8>().map_err(|_| {
                format!(
                    "{RC_DEPTH_VAR} is set but not a valid depth (got {raw:?}); \
                     refusing to guess — the rc recursion guard depends on this value"
                )
            })?;
        }
        if let Some(value) = var(TURN_VAR) {
            let raw = kaish_kernel::interpreter::value_to_string(&value);
            inv.turn = Some(TurnId::parse(raw.trim()).map_err(|e| {
                format!("{TURN_VAR} is set but does not name a turn (got {raw:?}): {e}")
            })?);
        }
        if let Some(value) = var(CAUSAL_VAR) {
            let raw = kaish_kernel::interpreter::value_to_string(&value);
            let claim: PeerCausalClaim = serde_json::from_str(raw.trim()).map_err(|e| {
                format!("{CAUSAL_VAR} is set but not valid causal JSON: {e}")
            })?;
            inv.tighten_from_peer_claim(&claim)
                .map_err(|r| format!("{CAUSAL_VAR} refused: {r}"))?;
        }
        Ok(inv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ShellIdentity {
        ShellIdentity {
            requester: PrincipalId::new(),
            performer: PrincipalId::new(),
            reviewer: Some(PrincipalId::new()),
            context: ContextId::new(),
            session: SessionId::new(),
        }
    }

    #[test]
    fn a_shell_origin_matches_only_the_complete_kernel_bound_tuple() {
        let who = identity();
        let turn = TurnId::new();
        let call = BlockId::new(who.context, who.performer, 1);
        let mut original = Invocation::new(who.requester, Some(who.context), who.session)
            .with_actor(who.performer, who.reviewer);
        original.tool_call = Some(call);
        original.bind_turn(turn, Some(7));
        let origin = original.bound_shell_origin().expect("a bound model call has a shell origin");
        let vars = original.shell_vars();
        let shell = Invocation::from_shell(&who, Some(who.context), |name| vars.get(name).cloned()).unwrap()
            .with_shell_origin(Some(origin.clone()));
        assert_eq!(shell.request_origin(), Some((who.context, turn, 7)));
        assert_eq!(shell.request_origin_tool_call(), Some(call));
        assert_eq!(shell.issuing_epoch(), None, "a shell origin is not continuation authority");
        let vars_only = Invocation::from_shell(&who, Some(who.context), |name| vars.get(name).cloned()).unwrap();
        assert_eq!(vars_only.request_origin(), None, "variables alone never carry an origin");
        for changed in [
            Invocation { principal_id: PrincipalId::new(), ..shell.clone() },
            Invocation { session_id: SessionId::new(), ..shell.clone() },
            Invocation { context_id: Some(ContextId::new()), ..shell.clone() },
            Invocation { actor_id: PrincipalId::new(), ..shell.clone() },
            Invocation { reviewer_id: None, ..shell.clone() },
            Invocation { turn: Some(TurnId::new()), ..shell.clone() },
            Invocation { tool_call: Some(BlockId::new(who.context, who.performer, 2)), ..shell.clone() },
        ] {
            assert_eq!(changed.request_origin(), None);
            assert_eq!(changed.request_origin_tool_call(), None);
        }
        let mut other_vars = vars.clone();
        other_vars.insert(TURN_VAR.to_string(), Value::String(TurnId::new().to_string()));
        let wrong_turn = Invocation::from_shell(&who, Some(who.context), |name| other_vars.get(name).cloned()).unwrap()
            .with_shell_origin(Some(origin.clone()));
        assert_eq!(wrong_turn.request_origin(), None);
        let switched = Invocation::from_shell(&who, Some(ContextId::new()), |name| vars.get(name).cloned()).unwrap()
            .with_shell_origin(Some(origin.clone()));
        assert_eq!(switched.request_origin(), None);
        let unbound = Invocation::new(who.requester, Some(who.context), who.session);
        assert!(unbound.bound_shell_origin().is_none());
        let mut direct = Invocation::new(who.requester, Some(who.context), who.session)
            .with_actor(who.performer, who.reviewer);
        direct.bind_turn(turn, Some(7));
        assert_eq!(direct.request_origin(), Some((who.context, turn, 7)));
    }

    #[test]
    fn foreground_shell_turn_requires_a_matching_shell_origin() {
        let who = identity();
        let turn = TurnId::new();
        let call = BlockId::new(who.context, who.performer, 1);
        let mut direct = Invocation::new(who.requester, Some(who.context), who.session)
            .with_actor(who.performer, who.reviewer);
        direct.tool_call = Some(call);
        direct.bind_turn(turn, Some(7));
        assert_eq!(direct.request_origin(), Some((who.context, turn, 7)));
        assert_eq!(direct.foreground_shell_turn(), None);

        let origin = direct.bound_shell_origin().unwrap();
        let bound_shell = direct.with_shell_origin(Some(origin.clone()));
        assert_eq!(bound_shell.foreground_shell_turn(), Some((who.context, turn)));
        assert_eq!(bound_shell.issuing_epoch(), Some(7));
        let vars = bound_shell.shell_vars();
        let local_shell = Invocation::from_shell(&who, Some(who.context), |name| vars.get(name).cloned()).unwrap();
        assert_eq!(local_shell.foreground_shell_turn(), None);
        let local_shell = local_shell.with_shell_origin(Some(origin));
        assert_eq!(local_shell.foreground_shell_turn(), Some((who.context, turn)));
        assert_eq!(local_shell.issuing_epoch(), None);

        for changed in [
            Invocation { principal_id: PrincipalId::new(), ..bound_shell.clone() },
            Invocation { session_id: SessionId::new(), ..bound_shell.clone() },
            Invocation { actor_id: PrincipalId::new(), ..bound_shell.clone() },
            Invocation { reviewer_id: None, ..bound_shell.clone() },
            Invocation { context_id: Some(ContextId::new()), ..bound_shell.clone() },
            Invocation { turn: Some(TurnId::new()), ..bound_shell.clone() },
            Invocation { tool_call: Some(BlockId::new(who.context, who.performer, 2)), ..bound_shell.clone() },
        ] {
            assert_eq!(changed.foreground_shell_turn(), None);
        }
    }

    #[test]
    fn request_origin_requires_the_original_requester_and_session() {
        let who = identity();
        let turn = TurnId::new();
        let mut original = Invocation::new(who.requester, Some(who.context), who.session)
            .with_actor(who.performer, who.reviewer);
        original.bind_turn(turn, Some(7));
        assert_eq!(original.request_origin(), Some((who.context, turn, 7)));
        let vars = original.shell_vars();
        let shell = Invocation::from_shell(&who, Some(who.context), |name| vars.get(name).cloned()).unwrap();
        assert_eq!(shell.request_origin(), None, "a shell cannot reconstruct a model request from KJ_TURN");
        for changed in [
            Invocation { principal_id: PrincipalId::new(), ..original.clone() },
            Invocation { session_id: SessionId::new(), ..original.clone() },
        ] {
            assert_eq!(changed.issuing_epoch(), Some(7), "continuation matching has its own contract");
            assert_eq!(changed.request_origin(), None, "a copied turn cannot speak for a different caller");
        }
        assert_eq!(Invocation { turn: Some(TurnId::new()), ..original.clone() }.request_origin(), None);
        assert_eq!(Invocation { context_id: Some(ContextId::new()), ..original.clone() }.request_origin(), None);
        assert_eq!(original.with_actor(PrincipalId::new(), None).request_origin(), None);
    }

    #[test]
    fn an_invocation_crosses_the_shell_whole() {
        let identity = identity();
        let context = ContextId::new();
        let mut sent = Invocation::new(identity.requester, Some(context), identity.session)
            .with_actor(identity.performer, identity.reviewer);
        sent.rc_depth = 3;
        sent.bind_turn(TurnId::new(), Some(7));
        let vars = sent.shell_vars();
        let got = Invocation::from_shell(&identity, Some(context), |name| vars.get(name).cloned()).unwrap();
        assert_eq!(sent.issuing_epoch(), Some(7));
        assert_eq!(got.issuing_epoch(), None, "KJ_TURN is attribution, not wake authority");
        assert_eq!(Invocation { context_id: Some(ContextId::new()), ..sent.clone() }.issuing_epoch(), None);
        assert_eq!(sent.clone().with_actor(PrincipalId::new(), None).issuing_epoch(), None);
        assert_eq!(
            (got.principal_id, got.actor_id, got.reviewer_id, got.context_id, got.session_id, got.rc_depth, got.turn),
            (sent.principal_id, sent.actor_id, sent.reviewer_id, sent.context_id, sent.session_id, sent.rc_depth, sent.turn),
        );
    }

    /// Outside a turn, `KJ_TURN` stays unset rather than naming nothing; a
    /// value that names no turn is an error.
    #[test]
    fn a_turn_is_named_only_inside_one() {
        let identity = identity();
        let outside = Invocation::new(identity.requester, None, identity.session);
        assert!(!outside.shell_vars().contains_key(TURN_VAR));
        let bad = Value::String("not-a-turn".into());
        let err = Invocation::from_shell(&identity, None, |name| (name == TURN_VAR).then(|| bad.clone()))
            .expect_err("a garbage turn must not parse");
        assert!(err.contains(TURN_VAR), "{err}");
    }

    /// Absent → 0 (an ordinary shell), a string or an Int propagates
    /// exactly, garbage errors loud and names the variable.
    #[test]
    fn rc_depth_parse_contract() {
        let identity = identity();
        let depth = |value: Option<Value>| {
            Invocation::from_shell(&identity, None, |name| (name == RC_DEPTH_VAR).then(|| value.clone()).flatten())
                .map(|inv| inv.rc_depth)
        };
        assert_eq!(depth(None), Ok(0));
        assert_eq!(depth(Some(Value::String("3".into()))), Ok(3));
        assert_eq!(depth(Some(Value::Int(2))), Ok(2));
        for bad in ["banana", "-1", "300", ""] {
            let err = depth(Some(Value::String(bad.into()))).expect_err(&format!("{bad:?} must not parse as a depth"));
            assert!(err.contains(RC_DEPTH_VAR), "error must name the var: {err}");
        }
    }

    #[test]
    fn self_peering_and_empty_ids_are_refused_at_zero_hops_before_spending_budget() {
        let inv = Invocation::new(PrincipalId::new(), Some(ContextId::new()), SessionId::new());
        assert_eq!(inv.hop_budget, DEFAULT_HOP_BUDGET);
        let refusal = inv
            .check_peer_crossing("kernel-a", "KERNEL-A", 1_000, None, None)
            .expect_err("case-insensitive self-peering must fail loudly");
        assert_eq!(refusal.kind, RefusalKind::Denied);
        assert!(refusal.reason.contains("0-hop self-peering"), "{refusal}");

        for (local, peer) in [("", "kernel-b"), ("kernel-a", ""), ("   ", "kernel-b")] {
            let err = inv
                .check_peer_crossing(local, peer, 1_000, None, None)
                .expect_err("empty kernel ids must fail closed");
            assert_eq!(err.kind, RefusalKind::Denied);
        }
    }

    #[test]
    fn peer_claim_tightens_budgets_never_raises_ceilings_and_fails_closed_past_chain_limit() {
        let mut inv = Invocation::new(PrincipalId::new(), Some(ContextId::new()), SessionId::new());
        inv.hop_budget = 2;
        inv.token_budget = Some(1_000);
        inv.deadline_epoch_ms = Some(5_000);
        inv.peer_kernel_id = Some("local-target".into());

        // Remote attempts to inflate all three ceilings and overwrite peer_kernel_id: must be ignored.
        let inflate = PeerCausalClaim {
            hop_budget: Some(99),
            token_budget: Some(999_999),
            deadline_epoch_ms: Some(99_999),
            visited_waiting_turns: vec!["turn-1".into()],
            pending_ask_chain: vec!["ask-1".into()],
            origin_kernel_id: Some("kernel-a".into()),
            peer_kernel_id: Some("spoofed-peer".into()),
        };
        inv.tighten_from_peer_claim(&inflate).unwrap();
        assert_eq!(inv.hop_budget, 2, "remote claim must never increase hop_budget");
        assert_eq!(inv.token_budget, Some(1_000), "remote claim must never increase token_budget");
        assert_eq!(inv.deadline_epoch_ms, Some(5_000), "remote claim must never extend deadline");
        assert_eq!(
            inv.peer_kernel_id.as_deref(),
            Some("local-target"),
            "remote claim must never overwrite local peer_kernel_id"
        );
        assert_eq!(inv.visited_waiting_turns, vec!["turn-1"]);
        assert_eq!(inv.pending_ask_chain, vec!["ask-1"]);

        // Remote tightens all three ceilings: must take the stricter values.
        let tighten = PeerCausalClaim {
            hop_budget: Some(1),
            token_budget: Some(400),
            deadline_epoch_ms: Some(4_000),
            ..Default::default()
        };
        inv.tighten_from_peer_claim(&tighten).unwrap();
        assert_eq!(inv.hop_budget, 1);
        assert_eq!(inv.token_budget, Some(400));
        assert_eq!(inv.deadline_epoch_ms, Some(4_000));

        // Exceeding MAX_CAUSAL_CHAIN_LEN fails closed with RefusalKind::Denied.
        let overflow = PeerCausalClaim {
            visited_waiting_turns: (0..=MAX_CAUSAL_CHAIN_LEN).map(|i| format!("t-{i}")).collect(),
            ..Default::default()
        };
        let err = inv
            .tighten_from_peer_claim(&overflow)
            .expect_err("overflowing causal chain must fail closed");
        assert_eq!(err.kind, RefusalKind::Denied);
        assert!(err.reason.contains("causal chain length limit"), "{err}");
    }

    #[test]
    fn bounded_a_b_a_round_trips_succeed_until_hop_deadline_or_token_exhaustion() {
        let mut start = Invocation::new(PrincipalId::new(), Some(ContextId::new()), SessionId::new());
        start.hop_budget = 2;
        start.token_budget = Some(500);
        start.deadline_epoch_ms = Some(10_000);

        // Hop 1: A -> B succeeds (hop_budget 2 -> 1, tokens 500 -> 300).
        let hop1 = start
            .check_peer_crossing("kernel-a", "kernel-b", 1_000, Some(200), Some("turn-a1"))
            .expect("A -> B should succeed");
        assert_eq!(hop1.hop_budget, 1);
        assert_eq!(hop1.token_budget, Some(300));
        assert_eq!(hop1.origin_kernel_id.as_deref(), Some("kernel-a"));
        assert_eq!(hop1.peer_kernel_id.as_deref(), Some("kernel-b"));

        // Hop 2: intentional B -> A round trip succeeds (new non-cyclic turn, hop_budget 1 -> 0).
        let hop2 = hop1
            .check_peer_crossing("kernel-b", "kernel-a", 2_000, Some(100), Some("turn-b1"))
            .expect("bounded B -> A round trip should succeed");
        assert_eq!(hop2.hop_budget, 0);
        assert_eq!(hop2.token_budget, Some(200));

        // Hop 3: hop_budget == 0 refuses loudly with Denied.
        let exhausted = hop2
            .check_peer_crossing("kernel-a", "kernel-b", 3_000, Some(10), Some("turn-a2"))
            .expect_err("hop_budget=0 must refuse");
        assert_eq!(exhausted.kind, RefusalKind::Denied);
        assert!(exhausted.reason.contains("hop_budget=0"), "{exhausted}");

        // Expired deadline refuses loudly even with hops remaining.
        let expired = hop1
            .check_peer_crossing("kernel-b", "kernel-a", 10_000, Some(10), None)
            .expect_err("expired deadline must refuse");
        assert_eq!(expired.kind, RefusalKind::Denied);
        assert!(expired.reason.contains("deadline expired"), "{expired}");

        // Exceeded token budget refuses loudly.
        let over_tokens = hop1
            .check_peer_crossing("kernel-b", "kernel-a", 2_000, Some(301), None)
            .expect_err("over-budget token request must refuse");
        assert_eq!(over_tokens.kind, RefusalKind::Denied);
        assert!(over_tokens.reason.contains("token budget"), "{over_tokens}");
    }

    #[test]
    fn approval_cycle_check_refuses_matching_pending_ask_or_waiting_turn() {
        let mut inv = Invocation::new(PrincipalId::new(), Some(ContextId::new()), SessionId::new());
        inv.record_pending_ask("ask-alpha-1").unwrap();
        inv.record_waiting_turn("kernel-a:ctx-1").unwrap();

        let by_ask = inv
            .check_approval_cycle(&["ASK-ALPHA-1".to_string()])
            .expect_err("case-insensitive pending ask cycle must refuse");
        assert_eq!(by_ask.kind, RefusalKind::Denied);
        assert!(by_ask.reason.contains("approval cycle") && by_ask.reason.contains("ASK-ALPHA-1"));

        let by_turn = inv
            .check_approval_cycle(&["KERNEL-A:CTX-1".to_string()])
            .expect_err("case-insensitive waiting turn cycle must refuse");
        assert_eq!(by_turn.kind, RefusalKind::Denied);
        assert!(by_turn.reason.contains("approval cycle") && by_turn.reason.contains("KERNEL-A:CTX-1"));

        inv.check_approval_cycle(&["kernel-b:ctx-2".to_string()])
            .expect("disjoint key must pass");
    }
}
