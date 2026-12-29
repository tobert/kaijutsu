//! `Invocation` — who asked for a piece of work, who performs it, and what it
//! is for. One value, copied whole at every hand-off (tool dispatch, the MCP
//! broker, `kj`, the shell crossing), so a new field is added once. No
//! thread-locals (D-12).

use std::collections::HashMap;

use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId, TurnId};
use kaish_kernel::ast::Value;

use crate::runtime::context_shell::ShellIdentity;

/// The shell variable carrying the rc recursion depth.
pub const RC_DEPTH_VAR: &str = "KJ_RC_DEPTH";
/// The shell variable naming the turn a command runs in; unset outside one.
pub const TURN_VAR: &str = "KJ_TURN";
/// The variables [`Invocation::shell_vars`] owns. A context's durable exports
/// share the scope [`Invocation::from_shell`] reads, so they may not use these.
pub const SHELL_VARS: [&str; 2] = [RC_DEPTH_VAR, TURN_VAR];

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
    /// True when this invocation originated from a `kaijutsu-ui` shell path
    /// rather than `kaijutsu-console` or trusted kernel lifecycle work.
    /// Console-only verbs (`kj::person::requires_console_subsystem`) are
    /// refused before dispatch.
    pub(crate) deny_console_only_verbs: bool,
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
            deny_console_only_verbs: false,
        }
    }

    /// Mark whether this invocation must refuse console-only `kj` verbs.
    pub(crate) fn with_deny_console_only_verbs(mut self, deny: bool) -> Self {
        self.deny_console_only_verbs = deny;
        self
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
}
