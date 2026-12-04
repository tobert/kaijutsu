//! `Invocation` — who asked for a piece of work, who performs it, and what it
//! is for. One value, copied whole at every hand-off (tool dispatch, the MCP
//! broker, `kj`, the shell crossing), so a new field is added once. No
//! thread-locals (D-12).

use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId};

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
            trace: TraceContext::empty(),
            rc_depth: 0,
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
}
