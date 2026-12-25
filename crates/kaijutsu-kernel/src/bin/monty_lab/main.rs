//! Disposable local experiment, not a server. No SSH, model, or live state.
use std::{io::{BufRead, Read}, path::Path, sync::Arc};
use anyhow::{Context, Result};
use clap::Parser;
use kaijutsu_kernel::{Kernel, KjDispatcher, drift::shared_drift_router, kernel_db::ContextRow,
    mcp::{CallContext, Capability, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        McpServerLike, servers::ShellServer},
    monty::{self, Adapter, INSTANCE, guest, shell_request}, vfs::{MemoryBackend, VfsOps}};
use kaijutsu_types::{ContextId, ContextState, DocKind, PrincipalId, SessionId};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

#[derive(Parser)]
#[command(about = "Disposable Monty experiment. Read one JSON object per line (up to 16 KiB). A memory fault can end this process.")]
struct Args {
    /// Arm the process-wide allocator budget and create a temporary kernel.
    #[arg(long)]
    arm: bool,
    /// Grant the lab context the writable shell, without host execution.
    #[arg(long)]
    grant_shell: bool,
    /// Grant the lab context the experimental Monty tool.
    #[arg(long)]
    grant_monty: bool,
    /// Call the kaish builtin through shell instead of the typed adapter.
    #[arg(long)]
    shell: bool,
    /// Require review instead of allowing the fixed command. Report the captured request without running it.
    #[arg(long)]
    review: bool,
    /// Cancel the first request when its worker starts. This does not preempt the interpreter.
    #[arg(long, conflicts_with = "review")]
    cancel_first: bool,
    /// Show the advertised tool schema and exit.
    #[arg(long)]
    schema: bool,
}

fn lab_context(kernel: &Kernel) -> Result<CallContext> {
    let actor = PrincipalId::new();
    let context = ContextId::new();
    let db = kernel.kernel_db().lock();
    let (reviewer, parent) = db.seed_test_root_console()?;
    let workspace = db.get_or_create_default_workspace(actor)?;
    db.insert_context_with_document(&ContextRow {
        context_id: context, label: Some("guest".into()), system_prompt: None,
        context_state: ContextState::Live, created_at: 0, created_by: actor, forked_from: None,
        fork_kind: None, archived_at: None, workspace_id: None, preset_id: None, concluded_at: None,
        last_activity_at: None, promoted_at: None, demoted_at: None, paused_at: None, origin_host: None,
        performer: None, supervisor_ctx: Some(parent), persona: None, board_id: None,
    }, workspace)?;
    db.note_supervisor_intent(context, Some(parent))?;
    db.assign_stand_in_character(context, actor)?;
    drop(db);
    kernel.blocks().create_document(context, DocKind::Conversation, None)?;
    Ok(CallContext::new(actor, context, SessionId::new(), kernel.id()).with_actor(actor, Some(reviewer)))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    anyhow::ensure!(args.arm, "disposable lab requires --arm");
    monty_alloc::set_hard_limit(Some(128 * 1024 * 1024)).map_err(anyhow::Error::msg)?;
    let kernel = Arc::new(Kernel::new_monty_lab(monty::make).await?);
    kernel.mount("/config/kernel", MemoryBackend::new()).await;
    let rule = if args.review { "ask" } else { "allow" };
    kernel.vfs().write_all(Path::new("/config/kernel/gate.toml"),
        format!("[global]\n{rule} = [\"monty\"]\n").as_bytes()).await?;
    let d = Arc::new(KjDispatcher::new(shared_drift_router(), kernel.blocks().clone(), kernel.kernel_db().clone(), kernel.clone()));
    d.set_self_arc();
    let broker = kernel.broker();
    broker.set_kj_dispatcher(&d).await;
    let ctx = lab_context(&kernel)?;
    let adapter = Arc::new(Adapter::new(Arc::downgrade(broker)));
    if args.schema {
        println!("{}", adapter.list_tools(&ctx).await?[0].input_schema);
    } else {
        broker.register(Arc::new(ShellServer::new(Arc::downgrade(broker))), InstancePolicy::for_shell(&kernel)).await?;
        broker.register(adapter, InstancePolicy::for_shell(&kernel)).await?;
        let mut grants = ContextToolBinding::new();
        if args.grant_shell { grants.grant(Capability::Facade("shell".into())); }
        if args.grant_monty { grants.grant(Capability::Instance(InstanceId::new(INSTANCE))); }
        broker.set_binding(ctx.require_context()?, grants).await?;
        let mut stdin = std::io::stdin().lock();
        for index in 0..16 {
            let mut line = String::new();
            if stdin.by_ref().take(16385).read_line(&mut line)? == 0 { break; }
            anyhow::ensure!(line.len() <= 16384, "request exceeds 16 KiB");
            let arguments = serde_json::from_str(&line).context("expected JSON")?;
            let request = if args.shell { shell_request(arguments) } else {
                Ok(KernelCallParams { instance: InstanceId::new(INSTANCE), tool: "monty".into(), arguments })
            };
            let result = match request {
                Ok(request) => {
                    let cancel = CancellationToken::new();
                    let call = broker.call_tool(request, &ctx, cancel.clone());
                    tokio::pin!(call);
                    tokio::select! {
                        result = &mut call => result,
                        _ = guest::STARTED.notified(), if args.cancel_first && index == 0 => {
                            cancel.cancel();
                            call.await
                        }
                    }
                }
                Err(e) => Err(e),
            };
            let output = match result {
                Ok(result) => result.structured.context("missing shell envelope")?,
                Err(e) if args.review && e.is_refusal(kaijutsu_types::RefusalKind::Pending) => {
                    let refusal = e.as_refusal().context("missing refusal")?;
                    let id = refusal.ask_id().context("missing ask id")?;
                    let asks = kernel.kernel_db().lock().list_pending_asks()?;
                    let ask = asks.iter().find(|row| row.request_id == id).context("no pending review")?;
                    json!({"error":e.to_string(), "source":ask.exec_source, "stdin":ask.exec_stdin, "description":ask.description})
                }
                Err(e) => json!({"error":e.to_string()}),
            };
            println!("{output}");
        }
    }
    kernel.shutdown_runtime_worker().await.map_err(anyhow::Error::msg)
}
