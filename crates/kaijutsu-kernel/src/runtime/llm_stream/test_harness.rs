//! The one place the turn tests spell out what a turn is given.

use super::*;
use crate::llm::Provider;
use kaijutsu_types::{BlockId, SessionId};

impl TurnParams {
    /// A turn as most tests run it: `player` asks, the scripted `provider`
    /// answers in `context`, and nothing is offered or recorded. A test sets
    /// the fields it is about.
    pub(super) fn for_test(
        kernel: &Arc<Kernel>,
        provider: Provider,
        context_id: ContextId,
        after_block_id: BlockId,
        player: PrincipalId,
    ) -> Self {
        Self {
            provider: Arc::new(provider),
            documents: kernel.blocks().clone(),
            context_id,
            model_name: "mock-model".into(),
            kernel: kernel.clone(),
            kernel_db: kernel.kernel_db().clone(),
            tools: vec![],
            after_block_id,
            system_prompt: "system".into(),
            max_output_tokens: Some(1024),
            context_window: None,
            stream_timeouts: StreamTimeouts::from_policy(kernel.timeouts()),
            tunables: SlotTunables::default(),
            conversation_cache: Arc::new(ConversationCache::new(8)),
            user_principal_id: player,
            provenance: None,
            tool_ctx: crate::mcp::CallContext::new(player, context_id, SessionId::new(), kernel.id())
                .with_cwd(std::path::PathBuf::from("/")),
            interrupt: ContextInterruptState::new(),
            origin: TurnOrigin::Autonomous,
            continuation_epoch: None,
            assist: false,
            selection_start: false,
        }
    }

    /// The lease `spawn_admitted_turn` would hand the turn.
    pub(super) fn lease(&self) -> TurnLease {
        self.kernel.turns().begin_with_interrupt(self.context_id, self.interrupt.clone())
    }

    /// The turn's future, under a lease of its own.
    pub(super) fn run(self) -> impl std::future::Future<Output = ()> {
        let lease = self.lease();
        process_llm_stream(self, lease)
    }
}
