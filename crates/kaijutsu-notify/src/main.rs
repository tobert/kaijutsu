//! `kaijutsu-notify`: standalone SSH/RPC subscriber daemon publishing
//! intentional `DriftKind::Notification` blocks and ledger ask alerts (immediate
//! for asks assigned to you, plus >= 2 minute stale escalations) to a fixed
//! `ntfy` UnifiedPush endpoint.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{Local, Timelike};
use clap::Parser;
use kaijutsu_client::{
    ConnectionStatus, HostKeyPolicy, KeyArgs, LedgerState, ServerEvent, SshConfig,
    spawn_actor_thread,
};
use kaijutsu_notify::{FilterDecision, NotifyPolicy, NtfyPublisher, PolicyGate, QuietHours};
use kaijutsu_types::{AskSummary, ContextId, PrincipalId};

#[derive(Parser, Debug)]
#[command(
    name = "kaijutsu-notify",
    about = "Publish intentional Kaijutsu notification drifts and ledger ask alerts to a fixed ntfy / UnifiedPush endpoint"
)]
struct Cli {
    /// SSH host of kaijutsu-server
    #[arg(long, default_value = "localhost")]
    host: String,

    /// SSH port of kaijutsu-server
    #[arg(long, default_value_t = 2222)]
    port: u16,

    /// SSH username (principal resolves from the key)
    #[arg(long)]
    user: Option<String>,

    /// Accept any server host key (testing only)
    #[arg(long)]
    insecure: bool,

    #[command(flatten)]
    key: KeyArgs,

    /// Fixed ntfy / UnifiedPush destination URL (outside agent control).
    /// Falls back to `KAIJUTSU_NTFY_URL`.
    #[arg(long)]
    ntfy_url: Option<String>,

    /// Optional file containing the ntfy bearer token.
    /// Falls back to `KAIJUTSU_NTFY_TOKEN_FILE`.
    #[arg(long)]
    ntfy_token_file: Option<PathBuf>,

    /// Coalesce duplicate sender/context notifications within this many seconds
    #[arg(long, default_value_t = 30)]
    coalesce_secs: u64,

    /// Optional quiet hours start in local HH:MM (e.g. 22:00)
    #[arg(long)]
    quiet_start: Option<String>,

    /// Optional quiet hours end in local HH:MM (e.g. 07:00)
    #[arg(long)]
    quiet_end: Option<String>,

    /// Also suppress urgent notifications during quiet hours
    #[arg(long)]
    quiet_suppress_urgent: bool,

    /// Optional path whose presence immediately disables publishing without restart
    #[arg(long)]
    disable_file: Option<PathBuf>,

    /// Include up to 160 chars of drift body / ask description in `summary` (off by default: content-free)
    #[arg(long)]
    include_summary: bool,

    /// Optional context UUID to restrict notifications to (e.g. person's console)
    #[arg(long)]
    target_context: Option<String>,

    /// Disable immediate push notifications for ledger asks assigned to you
    #[arg(long)]
    no_ledger_asks: bool,

    /// Notify if any open ledger ask sits unanswered for at least N seconds
    /// (default: 120; set to 0 to disable stale-ask alerts)
    #[arg(long, default_value_t = 120)]
    stale_ask_secs: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    let quiet_hours = match (&cli.quiet_start, &cli.quiet_end) {
        (Some(s), Some(e)) => Some(QuietHours::parse(s, e).map_err(anyhow::Error::msg)?),
        (None, None) => None,
        _ => anyhow::bail!("--quiet-start and --quiet-end must be specified together"),
    };

    let target_context = match cli.target_context.as_deref() {
        Some(raw) => Some(ContextId::parse(raw).context("invalid --target-context UUID")?),
        None => None,
    };

    let ntfy_url = cli
        .ntfy_url
        .or_else(|| std::env::var("KAIJUTSU_NTFY_URL").ok().filter(|s| !s.trim().is_empty()))
        .ok_or_else(|| anyhow::anyhow!("--ntfy-url or KAIJUTSU_NTFY_URL is required"))?;

    let token_file = cli
        .ntfy_token_file
        .or_else(|| {
            std::env::var("KAIJUTSU_NTFY_TOKEN_FILE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });

    let bearer_token = match token_file.as_deref() {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading token file {}", path.display()))?
                .trim()
                .to_string(),
        ),
        None => std::env::var("KAIJUTSU_NTFY_TOKEN").ok(),
    };

    let publisher = NtfyPublisher::new(ntfy_url.clone(), bearer_token)?;
    let stale_ask_after = (cli.stale_ask_secs > 0).then(|| Duration::from_secs(cli.stale_ask_secs));
    let gate = PolicyGate::new(NotifyPolicy {
        enabled: true,
        disable_file: cli.disable_file,
        include_summary: cli.include_summary,
        coalesce_window: Duration::from_secs(cli.coalesce_secs),
        quiet_hours,
        quiet_suppress_urgent: cli.quiet_suppress_urgent,
        target_context,
        notify_asks_for_me: !cli.no_ledger_asks,
        stale_ask_after,
    });

    let key_source = cli.key.key_source().context("resolving SSH key")?;
    let ssh_config = SshConfig {
        host: cli.host.clone(),
        port: cli.port,
        username: cli.user.unwrap_or_else(whoami::username),
        key_source,
        host_key_policy: HostKeyPolicy::from_insecure(cli.insecure),
    };

    let instance = format!("kaijutsu-notify-{}", uuid::Uuid::now_v7());
    let actor = spawn_actor_thread(ssh_config, None, instance, false)?;
    let mut events = actor.subscribe_events();
    let mut status = actor.watch_status();
    let mut ledger_rx = actor.ledger();

    let mut context_labels: HashMap<ContextId, String> = HashMap::new();
    let mut context_performers: HashMap<ContextId, String> = HashMap::new();
    let mut my_principal: Option<PrincipalId> = None;

    tracing::info!(
        host = %cli.host,
        port = cli.port,
        ntfy_url = %ntfy_url,
        content_free = !cli.include_summary,
        notify_asks_for_me = !cli.no_ledger_asks,
        stale_ask_secs = cli.stale_ask_secs,
        "kaijutsu-notify started"
    );

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut stale_tick = tokio::time::interval(Duration::from_secs(10));
    stale_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Dedicated publish worker so HTTP timeouts never stall the event broadcast
    // loop, with serial policy evaluation, bounded retry, and post-success commit.
    enum WorkerJob {
        Drift {
            context_id: ContextId,
            ctx_label: Option<String>,
            sender: String,
            block: kaijutsu_types::BlockSnapshot,
            now_ms: u64,
            local_min: u16,
        },
        LedgerSweep {
            asks: Vec<AskSummary>,
            me: Option<PrincipalId>,
            context_labels: HashMap<ContextId, String>,
            now_ms: u64,
            local_min: u16,
        },
    }
    let (pub_tx, mut pub_rx) = tokio::sync::mpsc::channel::<WorkerJob>(64);
    let mut worker_gate = gate;
    let worker_publisher = publisher;
    let _worker = tokio::spawn(async move {
        let retry_delays = [Duration::from_secs(1), Duration::from_secs(3)];
        while let Some(job) = pub_rx.recv().await {
            match job {
                WorkerJob::Drift {
                    context_id,
                    ctx_label,
                    sender,
                    block,
                    now_ms,
                    local_min,
                } => {
                    let decision = worker_gate.prepare(
                        context_id,
                        ctx_label,
                        sender.clone(),
                        &block,
                        now_ms,
                        local_min,
                    );
                    let payload = match decision {
                        FilterDecision::Publish(p) => p,
                        FilterDecision::Skip("not_notification_drift") => continue,
                        FilterDecision::Skip(reason) => {
                            tracing::debug!(reason, block = %block.id.to_key(), "skipped notification drift");
                            continue;
                        }
                    };
                    let mut delivered = false;
                    for attempt in 0..=retry_delays.len() {
                        match worker_publisher.publish(&payload).await {
                            Ok(()) => {
                                delivered = true;
                                break;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    attempt = attempt + 1,
                                    block = %block.id.to_key(),
                                    "failed to publish notification to ntfy"
                                );
                                if let Some(delay) = retry_delays.get(attempt) {
                                    tokio::time::sleep(*delay).await;
                                }
                            }
                        }
                    }
                    if delivered {
                        worker_gate.commit_published(
                            block.id,
                            context_id,
                            sender,
                            payload.priority,
                            now_ms,
                        );
                        tracing::info!(
                            context = %payload.context_id,
                            sender = %payload.sender,
                            priority = ?payload.priority,
                            "published notification drift"
                        );
                    }
                }
                WorkerJob::LedgerSweep {
                    asks,
                    me,
                    context_labels,
                    now_ms,
                    local_min,
                } => {
                    worker_gate.prune_closed_asks(&asks);
                    let candidates = worker_gate.prepare_ask_alerts(
                        &asks,
                        me,
                        &context_labels,
                        now_ms,
                        local_min,
                    );
                    for cand in candidates {
                        let mut delivered = false;
                        for attempt in 0..=retry_delays.len() {
                            match worker_publisher.publish(&cand.payload).await {
                                Ok(()) => {
                                    delivered = true;
                                    break;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        attempt = attempt + 1,
                                        ask_id = %cand.request_id,
                                        stage = ?cand.stage,
                                        "failed to publish ledger ask alert to ntfy"
                                    );
                                    if let Some(delay) = retry_delays.get(attempt) {
                                        tokio::time::sleep(*delay).await;
                                    }
                                }
                            }
                        }
                        if delivered {
                            worker_gate.commit_ask_published(cand.request_id.clone(), cand.stage);
                            tracing::info!(
                                ask_id = %cand.request_id,
                                stage = ?cand.stage,
                                sender = %cand.payload.sender,
                                "published ledger ask notification"
                            );
                        }
                    }
                }
            }
        }
    });

    let enqueue_ledger_sweep = |pub_tx: &tokio::sync::mpsc::Sender<WorkerJob>,
                                ledger_rx: &tokio::sync::watch::Receiver<LedgerState>,
                                my_principal: Option<PrincipalId>,
                                context_labels: &HashMap<ContextId, String>| {
        let asks: Vec<AskSummary> = ledger_rx.borrow().open.values().cloned().collect();
        let now = Local::now();
        let local_min = (now.hour() * 60 + now.minute()) as u16;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let _ = pub_tx.try_send(WorkerJob::LedgerSweep {
            asks,
            me: my_principal,
            context_labels: context_labels.clone(),
            now_ms,
            local_min,
        });
    };

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("SIGINT received, shutting down");
                break;
            }
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM received, shutting down");
                break;
            }
            changed = status.changed() => {
                if changed.is_err() {
                    break;
                }
                let current = status.borrow().clone();
                if matches!(current, ConnectionStatus::Connected { .. }) {
                    if let Ok(identity) = actor.whoami().await {
                        my_principal = Some(identity.principal_id);
                    }
                    if let Ok(list) = actor.list_contexts().await {
                        context_labels.clear();
                        context_performers.clear();
                        for c in list {
                            let label = if c.label.is_empty() { c.id.short() } else { c.label };
                            context_labels.insert(c.id, label);
                            if let Some(p) = c.performer {
                                context_performers.insert(c.id, p);
                            }
                        }
                    }
                    enqueue_ledger_sweep(&pub_tx, &ledger_rx, my_principal, &context_labels);
                    tracing::info!(contexts = context_labels.len(), "connected to kaijutsu-server");
                } else if let ConnectionStatus::Terminal { reason } = current {
                    anyhow::bail!("SSH actor reached terminal state: {reason}");
                }
            }
            changed = ledger_rx.changed() => {
                if changed.is_ok() {
                    enqueue_ledger_sweep(&pub_tx, &ledger_rx, my_principal, &context_labels);
                }
            }
            _ = stale_tick.tick() => {
                if matches!(*status.borrow(), ConnectionStatus::Connected { .. }) {
                    enqueue_ledger_sweep(&pub_tx, &ledger_rx, my_principal, &context_labels);
                }
            }
            evt = events.recv() => {
                match evt {
                    Ok(ServerEvent::BlockInserted { context_id, block }) => {
                        if block.kind != kaijutsu_types::BlockKind::Drift
                            || block.drift_kind != Some(kaijutsu_types::DriftKind::Notification)
                        {
                            continue;
                        }
                        let ctx_label = context_labels.get(&context_id).cloned();
                        let sender = block
                            .source_context
                            .and_then(|src| {
                                context_performers
                                    .get(&src)
                                    .or_else(|| context_labels.get(&src))
                                    .cloned()
                            })
                            .unwrap_or_else(|| block.id.principal_id.short());

                        let now = Local::now();
                        let local_min = (now.hour() * 60 + now.minute()) as u16;
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);

                        if let Err(e) = pub_tx.try_send(WorkerJob::Drift {
                            context_id,
                            ctx_label,
                            sender,
                            block: *block,
                            now_ms,
                            local_min,
                        }) {
                            tracing::warn!(error = %e, "publish queue full; dropping notification");
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(dropped = n, "event receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    Ok(())
}
