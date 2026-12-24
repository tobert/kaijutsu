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
    pub(crate) continuation: Option<(ContextId, PrincipalId, TurnId, i64)>,
    pub trace: TraceContext,
    /// Recursion depth from rc lifecycle dispatch (capped at `MAX_RC_DEPTH`
    /// in `rc/mod.rs`).
    pub rc_depth: u8,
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
            trace: TraceContext::empty(),
            rc_depth: 0,
        }
    }

    pub(crate) fn bind_turn(&mut self, turn: TurnId, epoch: Option<i64>) {
        self.turn = Some(turn);
        self.continuation = self.context_id.zip(epoch).map(|(context, epoch)| (context, self.actor_id, turn, epoch));
    }

    pub(crate) fn issuing_epoch(&self) -> Option<i64> {
        let (context, actor, turn, epoch) = self.continuation?;
        (self.context_id == Some(context) && self.actor_id == actor && self.turn == Some(turn)).then_some(epoch)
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
