//! `CallContext` — explicit execution context for every tool call.
//!
//! No thread-locals. For external MCPs, a documented subset flows via
//! MCP `_meta` under the `io.kaijutsu.v1.*` namespace.

use std::path::PathBuf;

use kaijutsu_types::{ContextId, KernelId, PrincipalId, SessionId};

pub use crate::invocation::TraceContext;
use crate::invocation::Invocation;
use super::error::{McpError, McpResult};

/// Explicit per-call context. Passed by reference to every
/// `McpServerLike::call_tool`, and to the engines behind the builtin servers.
#[derive(Clone, Debug)]
pub struct CallContext {
    pub inv: Invocation,
    pub kernel_id: KernelId,
    /// Working directory for file-touching tools. `None` means filesystem
    /// tools must reject.
    pub cwd: Option<PathBuf>,
    /// This invocation publishes a transcript pair before approval delivery.
    pub publishes_pair: bool,
    /// Only a single offered model shell call gets a slot. Never serialized into MCP metadata.
    pub(crate) yield_intent: Option<std::sync::Arc<parking_lot::Mutex<Option<crate::kj::yield_intent::YieldIntent>>>>,
    /// Remote `execution_rel_cwd` pinned during broker pre-dispatch review so
    /// `FileToolsServer` does not re-read a shifted cwd after awaiting approval.
    pub(crate) reviewed_rel_cwd: Option<String>,
    /// Canonical local path verified during broker pre-dispatch review so
    /// `FileToolsServer` rejects a swapped target before writing.
    pub(crate) reviewed_local_path: Option<String>,
    /// Set only on the broker's dispatch clone. Interactive hook callers
    /// cannot start a provider inspection or spend another call's review.
    pub(crate) reviewed_shell_binding: Option<crate::execution::Binding>,
    pub(crate) reviewed_commit: std::sync::Arc<std::sync::OnceLock<crate::runtime::commit_guard::Review>>,
}

impl CallContext {
    /// A call made for `context_id`, performed by its requester.
    pub fn new(
        principal_id: PrincipalId,
        context_id: ContextId,
        session_id: SessionId,
        kernel_id: KernelId,
    ) -> Self {
        Self::of(Invocation::new(principal_id, Some(context_id), session_id), kernel_id)
    }

    pub fn of(inv: Invocation, kernel_id: KernelId) -> Self {
        Self {
            inv,
            kernel_id,
            cwd: None,
            publishes_pair: false,
            yield_intent: None,
            reviewed_rel_cwd: None,
            reviewed_local_path: None,
            reviewed_shell_binding: None,
            reviewed_commit: Default::default(),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_actor(mut self, actor_id: PrincipalId, reviewer_id: Option<PrincipalId>) -> Self {
        self.inv = self.inv.with_actor(actor_id, reviewer_id);
        self
    }

    pub fn with_trace(mut self, trace: TraceContext) -> Self {
        self.inv.trace = trace;
        self
    }

    /// The context this call is for; an error for a call made for none.
    pub fn require_context(&self) -> McpResult<ContextId> {
        self.inv.context_id.ok_or_else(|| McpError::Protocol("this call was made for no context".into()))
    }

    /// Minimal context for tests.
    pub fn test() -> Self {
        let principal_id = PrincipalId::new();
        Self::new(
            principal_id,
            ContextId::new(),
            SessionId::new(),
            KernelId::new(),
        )
        .with_actor(principal_id, Some(PrincipalId::new()))
    }

    /// System-principal context used for broker-internal calls (e.g., the
    /// pump's `list_tools()` on ToolsChanged diff). No cwd; filesystem tools
    /// must reject. It is made for no context.
    pub fn system() -> Self {
        Self::of(Invocation::new(PrincipalId::system(), None, SessionId::new()), KernelId::new())
    }

    /// System-principal context for a specific `ContextId`. Used by
    /// `Broker::clear_binding` / `unregister` / resource-flush re-reads where
    /// the teardown path needs to address a specific context but there is no
    /// live user principal to attribute to.
    pub fn system_for_context(context_id: ContextId) -> Self {
        Self::new(
            PrincipalId::system(),
            context_id,
            SessionId::new(),
            KernelId::new(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_names_its_context_and_a_system_call_names_none() {
        let context = ContextId::new();
        let call = CallContext::new(PrincipalId::new(), context, SessionId::new(), KernelId::new());
        assert_eq!(call.inv.context_id, Some(context));
        assert_eq!(call.require_context().unwrap(), context);

        let system = CallContext::system();
        assert_eq!(system.inv.context_id, None);
        let err = system.require_context().expect_err("a system call has no context to give");
        assert!(err.to_string().contains("no context"), "{err}");
    }
}
