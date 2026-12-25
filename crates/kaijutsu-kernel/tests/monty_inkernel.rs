//! The experimental in-process Monty guest inside an ordinary kernel (no
//! allocator armed): gates at call time, no inheritance, runtime opt-in.
//! The lab's armed-allocator tests live in `monty_lab.rs`.
#![cfg(feature = "test-util")]

use std::path::Path;
use std::sync::Arc;

use kaijutsu_kernel::{Kernel, KjDispatcher, drift::shared_drift_router, kernel_db::ContextRow,
    mcp::{CallContext, Capability, ContextToolBinding, InstanceId, KernelCallParams, InstancePolicy, servers::ShellServer},
    vfs::{MemoryBackend, VfsOps}};
use kaijutsu_types::{ContextId, ContextState, DocKind, PrincipalId, SessionId};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// The guest admits one interpreter per process, so tests that run it queue.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    kernel: Arc<Kernel>,
    _dispatcher: Arc<KjDispatcher>,
    actor: PrincipalId,
    reviewer: PrincipalId,
    parent: ContextId,
}

async fn rig(enable: bool) -> Rig {
    let kernel = Arc::new(Kernel::new_ephemeral("monty-inkernel").await);
    kernel.mount("/config/kernel", MemoryBackend::new()).await;
    kernel.vfs().write_all(Path::new("/config/kernel/gate.toml"), b"[global]\nallow = [\"monty\"]\n").await.unwrap();
    let dispatcher = Arc::new(KjDispatcher::new(shared_drift_router(), kernel.blocks().clone(), kernel.kernel_db().clone(), kernel.clone()));
    dispatcher.set_self_arc();
    let broker = kernel.broker();
    broker.set_kj_dispatcher(&dispatcher).await;
    broker.set_db(kernel.kernel_db().clone()).await;
    broker.register(Arc::new(ShellServer::new(Arc::downgrade(broker))), InstancePolicy::for_shell(&kernel)).await.unwrap();
    #[cfg(feature = "monty-experiment")]
    if enable {
        kernel.enable_monty_experiment().await.unwrap();
    }
    #[cfg(not(feature = "monty-experiment"))]
    assert!(!enable);
    let (actor, reviewer, parent) = {
        let db = kernel.kernel_db().lock();
        let (reviewer, parent) = db.seed_test_root_console().unwrap();
        (PrincipalId::new(), reviewer, parent)
    };
    Rig { kernel, _dispatcher: dispatcher, actor, reviewer, parent }
}

impl Rig {
    /// A live context. `forked_from` makes it a fork child through the
    /// database's fork copy, so the binding it holds is what a fork gives it.
    fn context(&self, forked_from: Option<ContextId>) -> CallContext {
        let context = ContextId::new();
        let row = ContextRow {
            context_id: context, label: Some(format!("guest-{}", context.short())), system_prompt: None,
            context_state: ContextState::Live, created_at: 0, created_by: self.actor, forked_from,
            fork_kind: None, archived_at: None, workspace_id: None, preset_id: None, concluded_at: None,
            last_activity_at: None, promoted_at: None, demoted_at: None, paused_at: None, origin_host: None,
            performer: None, supervisor_ctx: Some(self.parent), persona: None, board_id: None,
        };
        {
            let mut db = self.kernel.kernel_db().lock();
            let workspace = db.get_or_create_default_workspace(self.actor).unwrap();
            match forked_from {
                Some(source) => db.insert_forked_context(&row, workspace, source, None).unwrap(),
                None => db.insert_context_with_document(&row, workspace).unwrap(),
            }
            db.note_supervisor_intent(context, Some(self.parent)).unwrap();
            db.assign_stand_in_character(context, self.actor).unwrap();
        }
        if forked_from.is_none() {
            self.kernel.blocks().create_document(context, DocKind::Conversation, None).unwrap();
        }
        CallContext::new(self.actor, context, SessionId::new(), self.kernel.id()).with_actor(self.actor, Some(self.reviewer))
    }

    async fn bind(&self, ctx: &CallContext, shell: bool, monty: bool, star: bool) {
        let mut grants = ContextToolBinding::new();
        if shell { grants.grant(Capability::Facade("shell".into())); }
        if monty { grants.grant(Capability::Instance(InstanceId::new("builtin.monty"))); }
        if star { grants.grant(Capability::AllInstances); }
        self.kernel.broker().set_binding(ctx.require_context().unwrap(), grants).await.unwrap();
    }

    /// The value a call returned, or everything it said when it did not return one.
    async fn call(&self, ctx: &CallContext, typed: bool, python: &str) -> Result<Value, String> {
        let params = if typed {
            KernelCallParams { instance: InstanceId::new("builtin.monty"), tool: "monty".into(), arguments: json!({"python":python}) }
        } else {
            KernelCallParams { instance: InstanceId::new("builtin.shell"), tool: "shell".into(),
                arguments: json!({"command":"monty", "stdin":python, "timeout_ms":2000}) }
        };
        match self.kernel.broker().call_tool(params, ctx, CancellationToken::new()).await {
            Ok(result) => {
                let envelope = result.structured.ok_or("no envelope")?;
                match envelope.get("data") {
                    Some(data) if !data.is_null() => Ok(data.clone()),
                    _ => Err(envelope.to_string()),
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(feature = "monty-experiment")]
mod enabled {
    use super::*;

    #[tokio::test]
    async fn explicit_grant_and_shell_run_python_on_both_entry_points() {
        let _one = SERIAL.lock().await;
        let rig = rig(true).await;
        let ctx = rig.context(None);
        rig.bind(&ctx, true, true, false).await;
        for typed in [false, true] {
            assert_eq!(rig.call(&ctx, typed, "sum(range(5))").await, Ok(json!(10)), "typed={typed}");
        }
    }

    #[tokio::test]
    async fn no_grant_star_or_missing_shell_is_denied_on_both_entry_points() {
        let _one = SERIAL.lock().await;
        let rig = rig(true).await;
        let cases = [("no monty grant", true, false, false), ("star only", false, false, true),
            ("star and shell", true, false, true), ("monty without shell", false, true, false)];
        for (name, shell, monty, star) in cases {
            let ctx = rig.context(None);
            rig.bind(&ctx, shell, monty, star).await;
            for typed in [false, true] {
                let got = rig.call(&ctx, typed, "sum(range(5))").await;
                assert!(got.is_err(), "{name} typed={typed} ran: {got:?}");
            }
        }
    }

    #[tokio::test]
    async fn revocation_takes_effect_on_the_next_call() {
        let _one = SERIAL.lock().await;
        let rig = rig(true).await;
        let ctx = rig.context(None);
        for typed in [false, true] {
            rig.bind(&ctx, true, true, false).await;
            assert_eq!(rig.call(&ctx, typed, "6*7").await, Ok(json!(42)));
            rig.bind(&ctx, true, false, false).await;
            let got = rig.call(&ctx, typed, "6*7").await;
            assert!(got.is_err(), "typed={typed} survived revoking builtin.monty: {got:?}");
            rig.bind(&ctx, false, true, false).await;
            let got = rig.call(&ctx, typed, "6*7").await;
            assert!(got.is_err(), "typed={typed} survived revoking the shell: {got:?}");
        }
    }

    #[tokio::test]
    async fn a_fork_child_of_a_granted_context_is_denied() {
        let _one = SERIAL.lock().await;
        let rig = rig(true).await;
        let parent = rig.context(None);
        rig.bind(&parent, true, true, false).await;
        // Persisted, as the rc lifecycle's grants are; the fork copies from the database.
        let source = parent.require_context().unwrap();
        let stored = rig.kernel.kernel_db().lock().get_context_binding(source).unwrap().expect("binding stored");
        assert!(stored.allows_tool(&InstanceId::new("builtin.monty"), "monty"), "the parent holds the grant");
        let child = rig.context(Some(source));
        for typed in [false, true] {
            assert!(rig.call(&parent, typed, "1").await.is_ok(), "the parent still runs it");
            let got = rig.call(&child, typed, "sum(range(5))").await;
            assert!(got.is_err(), "typed={typed} the fork child ran Monty: {got:?}");
        }
    }

    #[tokio::test]
    async fn the_time_limit_returns_an_error_and_the_next_call_runs() {
        let _one = SERIAL.lock().await;
        let rig = rig(true).await;
        let ctx = rig.context(None);
        rig.bind(&ctx, true, true, false).await;
        for typed in [false, true] {
            let got = rig.call(&ctx, typed, "while True: pass").await;
            assert!(got.unwrap_err().to_lowercase().contains("time limit"), "typed={typed}");
            assert_eq!(rig.call(&ctx, typed, "sum(range(5))").await, Ok(json!(10)), "typed={typed} did not recover");
        }
    }

    #[tokio::test]
    async fn without_an_armed_allocator_memory_is_unbounded_and_says_so() {
        // The guest must not pretend: no `max_memory` is set, so the check is off.
        assert!(!kaijutsu_kernel::monty::memory_is_bounded());
    }

    #[tokio::test]
    async fn a_feature_build_without_enable_has_neither_entry_point() {
        let _one = SERIAL.lock().await;
        let rig = rig(false).await;
        assert!(!rig.kernel.broker().list_instances().await.contains(&InstanceId::new("builtin.monty")));
        let ctx = rig.context(None);
        rig.bind(&ctx, true, true, false).await;
        for typed in [false, true] {
            let got = rig.call(&ctx, typed, "sum(range(5))").await;
            assert!(got.is_err(), "typed={typed} ran without enable: {got:?}");
        }
    }

    #[tokio::test]
    async fn enabling_twice_is_refused() {
        let rig = rig(true).await;
        assert!(rig.kernel.enable_monty_experiment().await.is_err());
    }
}

#[cfg(not(feature = "monty-experiment"))]
mod absent {
    use super::*;

    /// The default build compiles no guest: no instance, no kaish builtin.
    #[tokio::test]
    async fn the_default_build_has_no_monty_instance_or_builtin() {
        let rig = rig(false).await;
        assert!(!rig.kernel.broker().list_instances().await.contains(&InstanceId::new("builtin.monty")));
        let ctx = rig.context(None);
        rig.bind(&ctx, true, true, false).await;
        for typed in [false, true] {
            let got = rig.call(&ctx, typed, "sum(range(5))").await;
            assert!(got.is_err(), "typed={typed} ran in a default build: {got:?}");
        }
    }
}
