//! The kernel side of the bridge — everything that speaks Cap'n Proto.
//!
//! Deliberately thin, and deliberately *not* forked from `kaijutsu-mcp`: both
//! bridges consume `kaijutsu-client`'s `ActorHandle` unchanged. The actor owns
//! the SSH connection, the reconnect FSM, the liveness ping, and the automatic
//! re-subscribe on reconnect; nothing in this crate reimplements any of that.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use kaijutsu_client::{
    ActorHandle, ContextInfo, ContextMirror, FeedEvent, PeerConfig, PeerInvocation, SshConfig,
    connect_ssh, spawn_actor,
};
use kaijutsu_client::rpc::{KjCommandInfo, KjExecutionResult};
use kaijutsu_types::{BlockId, ContextId};
use tokio::sync::mpsc;

/// Per-process subscription identity.
///
/// The server dedupes block-event subscriptions by `(principal, instance)`. A
/// constant here would make two concurrent bridges steal each other's event
/// stream, so it is minted once per process — same reasoning as
/// `mcp_peer_instance()`.
fn acp_peer_instance() -> &'static str {
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| format!("kaijutsu-acp-{}", uuid::Uuid::new_v4()))
}

/// Collapse an ACP implementation name into a path-safe slug: lowercase
/// alphanumerics plus `-`/`_`/`.` survive, everything else (spaces, CJK,
/// punctuation) collapses to `-`, and runs of `-` merge. Shared core for
/// [`peer_nick_for_client`] (peer-registry nick) — ACP names are programmatic
/// identifiers supplied by another process, so keep the useful identifier
/// characters rather than putting arbitrary display text into the address.
fn slugify(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Turn an ACP implementation name into the stable address shown in the
/// kernel's peer registry.
pub fn peer_nick_for_client(name: &str) -> String {
    let slug = slugify(name);
    if slug.is_empty() { "acp/client".to_string() } else { format!("acp/{slug}") }
}

/// The addressed `kj` invocation that creates an ACP context. Keeping argv
/// construction pure makes the creation contract visible without a kernel.
/// A live connection to a kaijutsu kernel.
#[derive(Clone)]
pub struct KernelBridge {
    actor: ActorHandle,
    /// The character that performs a context this bridge creates. `None`
    /// is this connection's own character, which must not be a root.
    character: Option<String>,
    parent: Option<String>,
}

impl KernelBridge {
    /// Connect over SSH and bring the actor up to `Connected`.
    ///
    /// The eager `connect_ssh` + `bind_kernel` + `drop` is copied from
    /// kaijutsu-mcp on purpose: it fails fast on auth and kernel
    /// reachability *before* committing to a background actor that would
    /// otherwise retry a hopeless connection forever. The ~50ms re-handshake
    /// is the price.
    pub async fn connect(
        config: SshConfig,
        character: Option<String>,
        parent: Option<String>,
        connect_timeout: std::time::Duration,
    ) -> Result<Self> {
        let client = connect_ssh(config.clone())
            .await
            .context("ssh connect to kaijutsu-server")?;
        let (_kernel, kernel_id) = client.bind_kernel().await.map_err(|e| {
            let msg = e.to_string();
            // A wire-version mismatch is the one connect failure where the
            // human needs a single unambiguous line on stderr rather than
            // an anyhow chain: an ACP client's only diagnostic channel
            // before a session exists is stderr, and a rebuild is the fix.
            // `msg` already names both wire versions and, via
            // `wire_version_mismatch_message`, which side is stale — only
            // append the ACP-specific rebuild command when THIS binary is
            // the stale side; the kernel-stale case's message already tells
            // the operator to rebuild and restart the server, and appending
            // ACP-rebuild advice there would blame the side that's actually
            // correct.
            if msg.contains("client is stale") {
                eprintln!(
                    "kaijutsu-acp: wire version mismatch — {msg} Rebuild this binary: \
                     cargo build -p kaijutsu-acp"
                );
            } else if msg.contains("kernel is stale") {
                eprintln!("kaijutsu-acp: wire version mismatch — {msg}");
            }
            anyhow::Error::from(e)
        }).context("bind kernel")?;
        drop(client);
        tracing::info!(kernel = %kernel_id, "bound kernel");

        // `scope_blocks_to_context: false` — kernel-wide block events.
        //
        // An ACP client can hold several sessions at once (that is what
        // `session/list` is *for*), and each one needs its own block stream.
        // Scoping to a single joined context would starve every session but
        // the last one joined. The cost is the firehose kaijutsu-mcp scopes
        // away from; each session pump filters by context id. If that ever
        // bites, the fix is an actor per session, not a narrower filter.
        let actor = spawn_actor(config, None, acp_peer_instance().to_string(), false);

        // A fresh actor sits in Idle until something pokes it. Kick it, then
        // wait on the *level* mirror — `subscribe_status()` never replays the
        // edge, so a fast local handshake would hang a broadcast waiter
        // forever.
        //
        // The wait is **bounded**. The actor's reconnect FSM treats a failed
        // handshake as transient and retries with backoff forever; it never
        // reaches Terminal. An unbounded wait here therefore hangs the bridge
        // silently — an ACP client sees `initialize` go unanswered with no
        // hint why. Found by the first live smoke test, against a kernel too
        // old to serve `subscribeTurnEvents`. Bounding it turns "hangs" into
        // "says what went wrong and exits", which is the trade we want.
        let mut status = actor.watch_status();
        let _ = actor.whoami().await;
        let settled = tokio::time::timeout(
            connect_timeout,
            status.wait_for(|s| {
                matches!(
                    s,
                    kaijutsu_client::ConnectionStatus::Connected { .. }
                        | kaijutsu_client::ConnectionStatus::Terminal { .. }
                )
            }),
        )
        .await;
        match actor.current_status() {
            kaijutsu_client::ConnectionStatus::Connected { .. } => {}
            kaijutsu_client::ConnectionStatus::Terminal { reason } => {
                bail!("kernel connection terminal: {reason}");
            }
            other if settled.is_err() => {
                bail!(
                    "kernel did not reach Connected within {:?} (status: {other:?}). \
                     A handshake that keeps failing transiently usually means the \
                     running kaijutsu-server predates a wire method this client \
                     requires — check its log for 'Method not implemented' and \
                     rebuild/restart it.",
                    connect_timeout
                );
            }
            other => bail!("kernel connection ended in an unexpected state: {other:?}"),
        }

        Ok(Self {
            actor,
            character,
            parent,
        })
    }

    pub fn actor(&self) -> &ActorHandle {
        &self.actor
    }

    /// Advertise the ACP client process as one peer, independent of how many
    /// contexts it opens. `ActorHandle` remembers this registration and
    /// replays it after reconnect; cancelling the underlying SSH connection
    /// removes the server-side registration at process teardown.
    pub async fn attach_client_peer(&self, client_name: &str) -> Result<String> {
        let nick = peer_nick_for_client(client_name);
        let (peer_tx, peer_rx) = std::sync::mpsc::channel::<PeerInvocation>();
        std::thread::spawn(move || {
            while let Ok(invocation) = peer_rx.recv() {
                let _ = invocation.reply.send(Err(format!(
                    "ACP client peer does not implement action '{}'",
                    invocation.action
                )));
            }
        });
        self.actor
            .attach_peer(
                PeerConfig {
                    nick: nick.clone(),
                    instance: acp_peer_instance().to_string(),
                },
                peer_tx,
            )
            .await
            .context("attach ACP client peer")?;
        Ok(nick)
    }

    pub async fn list_contexts(&self) -> Result<Vec<ContextInfo>> {
        self.actor
            .list_contexts()
            .await
            .context("list contexts")
    }

    /// Read the durable kaish cwd for one context without depending on the
    /// actor's ambient joined context.
    pub async fn context_cwd(&self, context_id: ContextId) -> Result<Option<PathBuf>> {
        self.actor
            .get_context_cwd(context_id)
            .await
            .context("get context cwd")
            .map(|cwd| cwd.map(PathBuf::from))
    }

    /// Reassert an ACP attachment's cwd as durable kaish state.
    pub async fn set_context_cwd(&self, context_id: ContextId, cwd: &std::path::Path) -> Result<()> {
        if !cwd.is_absolute() {
            bail!("ACP cwd must be absolute: {}", cwd.display());
        }
        let cwd = cwd
            .to_str()
            .with_context(|| format!("ACP cwd is not valid UTF-8: {}", cwd.display()))?;
        self.actor
            .set_context_cwd(context_id, cwd)
            .await
            .with_context(|| format!("set context cwd to {cwd}"))
    }

    /// Archive one context with `kj context archive <id> --confirm`, run
    /// from the context it was created from, so its archive rc lifecycle
    /// runs. The caller has already decided, so it confirms. A refusal is an
    /// error carrying the kernel's message.
    pub async fn archive_context(&self, context_id: ContextId) -> Result<()> {
        self.actor
            .archive_context_from_parent(context_id)
            .await
            .map_err(|e| anyhow::anyhow!("kj context archive {}: {e}", context_id.short()))
    }

    /// Replace this connection's MCP servers for one context; an empty list
    /// withdraws them. The outer error is the RPC; the inner one is the
    /// kernel's refusal, which names the server.
    pub async fn declare_mcp_servers(
        &self,
        context_id: ContextId,
        servers: Vec<kaijutsu_client::ContextMcpServerDecl>,
    ) -> Result<Result<Vec<String>, kaijutsu_client::ContextMcpRefusal>> {
        self.actor
            .declare_context_mcp_servers(context_id, servers)
            .await
            .context("declare context MCP servers")
    }

    /// Read the context's authoritative, loadout-filtered `kj` command surface.
    pub async fn kj_command_catalog(&self, context_id: ContextId) -> Result<Vec<KjCommandInfo>> {
        self.actor
            .get_kj_command_catalog(context_id)
            .await
            .context("get kj command catalog")
    }

    /// Execute structured `kj` argv against the context without changing the
    /// actor connection's ambient context.
    pub async fn execute_kj(
        &self,
        context_id: ContextId,
        argv: Vec<String>,
    ) -> Result<KjExecutionResult> {
        self.actor
            .execute_kj(context_id, argv)
            .await
            .context("execute addressed kj command")
    }

    /// Bind an ACP session to its context with `kj session attach --agent acp
    /// --session <id>`, then join it. The kernel finds or creates the context
    /// (keyed by the session id), replaces a dead one, and picks the label.
    /// A new context starts in `cwd`, so its create lifecycle runs there; a
    /// context the kernel refuses `cwd` for is archived again and reported as
    /// [`CwdRefused`].
    pub async fn attach_session(&self, session_id: &str, cwd: &std::path::Path) -> Result<AttachedSession> {
        let cwd = cwd
            .to_str()
            .with_context(|| format!("ACP cwd is not valid UTF-8: {}", cwd.display()))?;
        let host = hostname::get().ok().and_then(|h| h.into_string().ok());
        let argv = attach_argv(session_id, self.character.as_deref(), cwd, host.as_deref());
        let parent = self.parent_context().await?;
        let data = self.run_kj(parent, argv, "kj session attach").await?;
        let attached = AttachedSession::from_data(&data)?;
        if attached.created
            && let Some(refused) = data.get("cwd_refused").and_then(serde_json::Value::as_str)
        {
            if let Err(e) = self.archive_context(attached.context_id).await {
                tracing::warn!(context = %attached.context_id.short(), error = %e, "could not archive a context created without its cwd");
            }
            return Err(anyhow::Error::new(CwdRefused(refused.to_string())));
        }
        if let Some(previous) = data.get("previous_context").filter(|v| !v.is_null()) {
            tracing::info!(context = %attached.context_id.short(), %previous, "the session's earlier context was dead; bound a fresh one");
        }
        self.actor
            .join_context(attached.context_id)
            .await
            .with_context(|| format!("join context {}", attached.context_id.short()))?;
        Ok(attached)
    }

    /// The top-level `acp` bindings the kernel holds, from `kj session list
    /// --agent acp`: the sessions a client may load.
    pub async fn bound_sessions(&self) -> Result<Vec<BoundSession>> {
        let parent = self.parent_context().await?;
        let data = self
            .run_kj(parent, ["session", "list", "--agent", AGENT].map(String::from).to_vec(), "kj session list")
            .await?;
        let rows = data.as_array().context("kj session list returned no array")?;
        rows.iter()
            .filter(|row| row.get("subagent_id").is_none_or(serde_json::Value::is_null))
            .map(|row| {
                let text = |key: &str| {
                    row.get(key)
                        .and_then(serde_json::Value::as_str)
                        .with_context(|| format!("kj session list row has no {key}"))
                };
                let id = text("context_id")?;
                Ok(BoundSession {
                    session_id: text("session_id")?.to_string(),
                    context_id: ContextId::parse(id).with_context(|| format!("kj session list context_id '{id}'"))?,
                    live: row.get("live").and_then(serde_json::Value::as_bool).context("kj session list row has no live")?,
                })
            })
            .collect()
    }

    /// The context an attach or list runs from: `--parent`, else the
    /// kernel's only root console.
    async fn parent_context(&self) -> Result<ContextId> {
        let contexts = self.list_contexts().await?;
        let parent = kaijutsu_client::choose_parent(self.parent.as_deref(), &contexts)
            .map_err(|e| anyhow::anyhow!("ACP session: {e}"))?;
        if parent.source == kaijutsu_client::ParentSource::OnlyRoot {
            tracing::warn!(parent = %parent.label, "no --parent given; binding under the kernel's only root context");
        }
        Ok(parent.context_id)
    }

    /// Run one `kj` verb from `from` and return its `.data`. A refusal, a
    /// non-zero exit, and a gate hold (which names its ask) are errors.
    async fn run_kj(&self, from: ContextId, argv: Vec<String>, what: &str) -> Result<serde_json::Value> {
        let result = match self.actor.execute_kj_quiet(from, argv).await {
            Ok(result) => result,
            Err(kaijutsu_client::CallError::Refused(refusal)) if refusal.ask_id().is_some() => {
                bail!("{what} is held for approval ({refusal}); ask {}", refusal.ask_id().unwrap_or_default());
            }
            Err(e) => bail!("{what} failed: {e}"),
        };
        if result.exit_code != 0 {
            let detail = if result.stderr.trim().is_empty() { &result.stdout } else { &result.stderr };
            return Err(anyhow::Error::new(KjRefused(format!("{what} refused: {}", detail.trim()))));
        }
        result.data.with_context(|| format!("{what} succeeded without data"))
    }

    /// Subscribe to a context's change feed and hydrate a fresh
    /// [`ContextMirror`] over it: subscribe first, then fetch a snapshot with
    /// `getBlocks`, then apply it. Keep both halves the caller gets back:
    /// apply later deliveries straight to the mirror, and redo this whole
    /// dance on `FeedEvent::Resubscribed` (via [`Self::rehydrate_context`] —
    /// no new subscription needed, the actor already re-subscribed) or
    /// `FeedEvent::Terminated` (call this method again — the old receiver is
    /// dead, nothing published on it during the outage is recoverable).
    pub async fn hydrate_context(
        &self,
        context_id: ContextId,
    ) -> Result<(ContextMirror, mpsc::Receiver<FeedEvent>)> {
        self.actor
            .hydrate_context(context_id)
            .await
            .with_context(|| format!("hydrate context {}", context_id.short()))
    }

    /// Fetch the snapshot for rehydration after `FeedEvent::Resubscribed`.
    /// The actor has already re-subscribed by the time that event arrives, so
    /// there is no new receiver; the caller keeps reading the same `feed_rx`
    /// and applies this snapshot onto its buffering mirror.
    pub async fn rehydrate_context(
        &self,
        context_id: ContextId,
    ) -> Result<(Vec<kaijutsu_types::BlockSnapshot>, u64)> {
        self.actor
            .fetch_context_snapshot(context_id)
            .await
            .with_context(|| format!("fetch context snapshot for {}", context_id.short()))
    }

    /// Write `text` into the context's input doc and submit it as a chat turn.
    ///
    /// Returns the block id `submit_input` minted for the prompt.
    pub async fn send_prompt(&self, context_id: ContextId, text: &str) -> Result<BlockId> {
        let state = self.actor.get_input_state(context_id).await?;
        // Char count, not `.len()`. `edit_input`'s `pos`/`delete` are character
        // offsets; a byte length here truncates or over-deletes the moment
        // anyone types non-ASCII.
        let existing = state.content.chars().count() as u64;
        self.actor
            .edit_input(context_id, 0, text, existing)
            .await
            .context("write input doc")?;
        let result = self
            .actor
            .submit_input(context_id, false)
            .await
            .context("submit input")?;
        Ok(result.block_id)
    }

    /// Interrupt the running turn. `immediate: false` is the soft stop — the
    /// in-flight model call finishes, so the block is a complete phrase and
    /// only the agentic loop halts. That is the right default for a user
    /// pressing Esc on a phone.
    pub async fn interrupt(&self, context_id: ContextId, immediate: bool) -> Result<bool> {
        self.actor
            .interrupt_context(context_id, immediate)
            .await
            .context("interrupt context")
    }
}

/// The agent host name ACP sessions are bound under.
pub const AGENT: &str = "acp";

/// The `kj session attach` argv for an ACP session.
fn attach_argv(session_id: &str, character: Option<&str>, cwd: &str, host: Option<&str>) -> Vec<String> {
    let mut argv: Vec<String> = ["session", "attach", "--agent", AGENT, "--session", session_id, "--cwd", cwd]
        .into_iter()
        .map(String::from)
        .collect();
    if let Some(host) = host.filter(|host| !host.is_empty()) {
        argv.extend(["--host".to_string(), host.to_string()]);
    }
    if let Some(character) = character {
        argv.extend(["--character".to_string(), character.to_string()]);
    }
    argv
}

/// The kernel refused the session cwd for a new context: it is not a
/// directory the kernel's shell can enter. ACP reports it as `invalid_cwd`.
#[derive(Debug)]
pub struct CwdRefused(pub String);

impl std::fmt::Display for CwdRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CwdRefused {}

/// The kernel refused a `kj` verb the bridge ran; the message is the kernel's.
#[derive(Debug)]
pub struct KjRefused(pub String);

impl std::fmt::Display for KjRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KjRefused {}

/// What `kj session attach` answered for an ACP session.
#[derive(Debug, Clone)]
pub struct AttachedSession {
    pub context_id: ContextId,
    /// The kernel's label for the context.
    pub label: String,
    /// True when the kernel made a context (a first attach, or the
    /// replacement of a dead one).
    pub created: bool,
}

impl AttachedSession {
    fn from_data(data: &serde_json::Value) -> Result<Self> {
        let id = data
            .get("context_id")
            .and_then(serde_json::Value::as_str)
            .context("kj session attach returned no context_id")?;
        Ok(Self {
            context_id: ContextId::parse(id).with_context(|| format!("kj session attach context_id '{id}'"))?,
            label: data.get("label").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
            created: data.get("created").and_then(serde_json::Value::as_bool).unwrap_or(false),
        })
    }
}

/// One `acp` binding: the session id a client holds and its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSession {
    pub session_id: String,
    pub context_id: ContextId,
    /// False once the context is archived or concluded; the kernel replaces
    /// it on the next attach.
    pub live: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attach_names_the_session_cwd_host_and_character() {
        assert_eq!(
            attach_argv("sid-1", Some("coder"), "/work/proj", Some("zorak")),
            ["session", "attach", "--agent", "acp", "--session", "sid-1", "--cwd", "/work/proj", "--host", "zorak", "--character", "coder"]
        );
        assert_eq!(
            attach_argv("sid-1", None, "/w", None),
            ["session", "attach", "--agent", "acp", "--session", "sid-1", "--cwd", "/w"]
        );
    }

    #[test]
    fn an_attach_reply_without_a_context_id_is_an_error() {
        let ok = serde_json::json!({"context_id": ContextId::new().to_hex(), "label": "acp-x-1234", "created": true});
        assert!(AttachedSession::from_data(&ok).unwrap().created);
        assert!(AttachedSession::from_data(&serde_json::json!({"label": "x"})).is_err());
    }

    #[test]
    fn the_instance_id_is_stable_within_a_process() {
        // Stability matters: the server's (principal, instance) dedupe must
        // replace our subscription on reconnect, not stack a second one.
        assert_eq!(acp_peer_instance(), acp_peer_instance());
        assert!(acp_peer_instance().starts_with("kaijutsu-acp-"));
    }

    #[test]
    fn client_name_becomes_namespaced_peer_nick() {
        assert_eq!(peer_nick_for_client("toad"), "acp/toad");
        assert_eq!(peer_nick_for_client("Zed Industries"), "acp/zed-industries");
        assert_eq!(peer_nick_for_client("Happy/手机"), "acp/happy");
    }

    #[test]
    fn empty_client_name_has_a_safe_fallback() {
        assert_eq!(peer_nick_for_client(" \t/ "), "acp/client");
    }
}
