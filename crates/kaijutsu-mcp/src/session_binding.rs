//! Binding a host agent session to the kaijutsu context that mirrors it.
//!
//! The kernel owns the binding (`kj session attach`, table `agent_sessions`).
//! This module is the client side: it runs the verb lazily, the first time an
//! event or tool call names a session, and caches the answer for this
//! connection. The cache dies with the connection: after a reconnect (a
//! kernel restart) the next call attaches again, and the kernel answers with
//! the same context.

use std::collections::HashMap;
use std::path::Path;

use kaijutsu_client::{Mirrored, AttachError, AttachedSession, CallError, ParentSource, PeerConfig, SessionAttach};
use kaijutsu_client::rpc::KjExecutionResult;
use kaijutsu_types::ContextId;

use crate::RemoteState;

/// The binding a managed sidecar expects to find. These IDs select what to
/// check; the authenticated connection still needs kernel authorization.
#[derive(Clone)]
pub struct ManagedSession {
    pub context: ContextId,
    pub parent: ContextId,
    pub agent: String,
    pub session: String,
}

/// A subagent of a bound session, as the host names it.
#[derive(Debug, Clone, Copy)]
pub struct Subagent<'a> {
    pub id: &'a str,
    pub kind: Option<&'a str>,
}

/// A context bound to a session or subagent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub context_id: ContextId,
    pub label: String,
    /// The newest session-log position the context mirrored when it was bound.
    pub mirrored: Mirrored,
}

/// Why a session could not be bound. A binding the gate holds carries the
/// ask that releases it; the next call tries again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindError {
    pub message: String,
    pub ask_id: Option<String>,
}

impl BindError {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), ask_id: None }
    }

    fn managed_unverified() -> Self {
        Self::new("Could not verify the managed sidecar session")
    }
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BindError {}

/// How long a bind waits for the kernel connection to come up.
const CONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    agent: String,
    session_id: String,
    subagent_id: Option<String>,
}

/// The bindings this connection has made, valid for one connection epoch.
#[derive(Default)]
pub struct SessionBindings {
    epoch: u64,
    bound: HashMap<Key, Bound>,
}

impl SessionBindings {
    /// Forget every binding made on an earlier connection.
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.bound.clear();
            self.epoch = epoch;
        }
    }
}

/// This process's working directory as a `--cwd` value. `None` when it is
/// unreadable or not UTF-8, which is logged: the kernel then picks the cwd.
pub(crate) fn client_cwd() -> Option<String> {
    match std::env::current_dir() {
        Ok(dir) => dir.into_os_string().into_string().map_err(|dir| {
            tracing::warn!(?dir, "the working directory is not UTF-8; binding without --cwd");
        }).ok(),
        Err(error) => {
            tracing::warn!(%error, "the working directory is unreadable; binding without --cwd");
            None
        }
    }
}

impl RemoteState {
    /// The context bound to `session_id` (or to its `subagent`), attaching it
    /// first when this connection has not. A top-level session is also
    /// joined and attached as a peer, since `shell` acts as it.
    /// `recheck` asks the kernel again even on a cache hit, so a context
    /// archived under a live session is replaced; a prompt does this once a
    /// turn. Managed sessions always check the existing binding and never replace it.
    pub async fn ensure_bound(
        &self,
        agent: &str,
        session_id: &str,
        subagent: Option<Subagent<'_>>,
        recheck: bool,
    ) -> Result<Bound, BindError> {
        if let Some(pin) = &self.managed_session {
            if agent != pin.agent || session_id != pin.session || subagent.is_some() {
                return Err(BindError::managed_unverified());
            }
            self.await_connected().await;
            let _bind = self.bindings.lock().await;
            let epoch = self.actor.connection_epoch();
            let bound = self.verify_managed_session(pin).await?;
            if self.actor.connection_epoch() != epoch {
                return Err(BindError::managed_unverified());
            }
            self.activate(&bound).await.map_err(|_| BindError::managed_unverified())?;
            if self.actor.connection_epoch() != epoch {
                return Err(BindError::managed_unverified());
            }
            return Ok(bound);
        }
        if session_id.trim().is_empty() {
            return Err(BindError::new("no session id to bind"));
        }
        self.await_connected().await;
        let mut state = self.bindings.lock().await;
        state.sync_epoch(self.actor.connection_epoch());

        let top_key = Key { agent: agent.into(), session_id: session_id.into(), subagent_id: None };
        let top = match state.bound.get(&top_key) {
            Some(bound) if !recheck => bound.clone(),
            cached => {
                let cached = cached.map(|bound| bound.context_id);
                let bound = self.attach_session(agent, session_id).await?;
                if cached.is_some_and(|old| old != bound.context_id) {
                    // A replaced session context takes its subagents' bindings with it.
                    state.bound.retain(|key, _| !(key.agent == agent && key.session_id == session_id));
                }
                state.bound.insert(top_key, bound.clone());
                bound
            }
        };
        // The connection follows the newest top-level session: after `/clear`
        // the old binding stays cached but `shell` must act in the new one.
        self.activate(&top).await?;

        let Some(subagent) = subagent else { return Ok(top) };
        let key = Key { agent: agent.into(), session_id: session_id.into(), subagent_id: Some(subagent.id.into()) };
        if let Some(bound) = state.bound.get(&key) {
            return Ok(bound.clone());
        }
        let attach = SessionAttach {
            agent,
            session: session_id,
            subagent: Some((subagent.id, subagent.kind)),
            character: self.character.as_deref(),
            ..Default::default()
        };
        let bound = Self::bound_of(self.run_attach(top.context_id, &attach).await?);
        state.bound.insert(key, bound.clone());
        Ok(bound)
    }

    /// Wait, bounded by [`CONNECT_WAIT`], for the actor's first connection,
    /// so a call made right after startup binds instead of failing on
    /// "connecting". Only before the first handshake: during a later outage
    /// a hook must answer at once, and the call fails with its own error.
    async fn await_connected(&self) {
        use kaijutsu_client::ConnectionStatus;
        if self.actor.connection_epoch() != 0 {
            return;
        }
        let mut status = self.actor.watch_status();
        if matches!(*status.borrow(), ConnectionStatus::Connected { .. }) {
            return;
        }
        // A fresh actor stays idle until a command reaches it.
        if matches!(*status.borrow(), ConnectionStatus::Idle) {
            let _ = self.actor.whoami().await;
        }
        let settled = tokio::time::timeout(
            CONNECT_WAIT,
            status.wait_for(|s| matches!(s, ConnectionStatus::Connected { .. } | ConnectionStatus::Terminal { .. })),
        )
        .await;
        if settled.is_err() {
            tracing::warn!("the kernel connection is not up after {CONNECT_WAIT:?}; the call goes ahead and reports its own error");
        }
    }

    /// The cached binding for a top-level session, without attaching.
    pub async fn bound(&self, agent: &str, session_id: &str) -> Option<Bound> {
        let mut state = self.bindings.lock().await;
        state.sync_epoch(self.actor.connection_epoch());
        state.bound.get(&Key { agent: agent.into(), session_id: session_id.into(), subagent_id: None }).cloned()
    }

    /// The cached binding for one subagent of a session, without attaching.
    pub async fn bound_subagent(&self, agent: &str, session_id: &str, subagent_id: &str) -> Option<Bound> {
        let mut state = self.bindings.lock().await;
        state.sync_epoch(self.actor.connection_epoch());
        state.bound.get(&Key { agent: agent.into(), session_id: session_id.into(), subagent_id: Some(subagent_id.into()) }).cloned()
    }

    /// Drop one subagent's binding, once its context is queued for archive.
    pub async fn forget_subagent(&self, agent: &str, session_id: &str, subagent_id: &str) {
        let mut state = self.bindings.lock().await;
        state.sync_epoch(self.actor.connection_epoch());
        state.bound.remove(&Key { agent: agent.into(), session_id: session_id.into(), subagent_id: Some(subagent_id.into()) });
    }

    /// Drop a session's bindings. Returns the top-level one and its
    /// subagents'.
    async fn forget(&self, agent: &str, session_id: &str) -> Option<(Bound, Vec<Bound>)> {
        let mut state = self.bindings.lock().await;
        state.sync_epoch(self.actor.connection_epoch());
        let mut subagents = Vec::new();
        state.bound.retain(|key, bound| {
            let child = key.agent == agent && key.session_id == session_id && key.subagent_id.is_some();
            if child {
                subagents.push(bound.clone());
            }
            !child
        });
        let top = state.bound.remove(&Key { agent: agent.into(), session_id: session_id.into(), subagent_id: None })?;
        Some((top, subagents))
    }

    /// Archive an ended session's context and its subagents' contexts, the
    /// children first so none is left live under an archived supervisor, and
    /// drop the bindings. The kernel's bindings decide what is archived, so
    /// children this connection never cached (after a reconnect) are not
    /// stranded; the cache is the fallback only when the kernel cannot be
    /// asked. Each archive is bounded by `timeout`. `Ok(None)` when the
    /// session has no binding. The first failure is returned after every
    /// archive has been tried.
    pub async fn archive_session(
        &self,
        agent: &str,
        session_id: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<Bound>, String> {
        let cached = self.forget(agent, session_id).await;
        let read = match tokio::time::timeout(timeout, self.kernel_bindings(agent, session_id)).await {
            Ok(read) => read,
            Err(_) => Err("reading the session's bindings timed out".to_string()),
        };
        let (top, subagents) = match (read, cached.clone()) {
            (Ok(Some(bindings)), _) => bindings,
            (Ok(None), _) => return Ok(None),
            (Err(e), Some((top, children))) => {
                tracing::error!("{e}; archiving only what this connection cached");
                (Some(top), children)
            }
            (Err(e), None) => return Err(format!("could not read the session's bindings: {e}")),
        };
        let mut first_error = None;
        for bound in subagents.iter().chain(top.iter()) {
            let outcome = match tokio::time::timeout(timeout, self.actor.archive_context_from_parent(bound.context_id)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(format!("could not archive {} ({}): {e}", bound.label, bound.context_id.short())),
                Err(_) => Err(format!("archiving {} ({}) timed out", bound.label, bound.context_id.short())),
            };
            match outcome {
                Ok(()) => tracing::info!(context = %bound.context_id.short(), label = %bound.label, "archived an ended session's context"),
                Err(e) => {
                    tracing::error!("{e}; its label stays in the active set");
                    first_error.get_or_insert(e);
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(top.or_else(|| cached.map(|(top, _)| top))),
        }
    }

    /// Read the expected context through the same authorization as `kj session show`.
    /// A missing or different binding must not fall through to session attach.
    pub(crate) async fn verify_managed_session(&self, pin: &ManagedSession) -> Result<Bound, BindError> {
        let expected = pin.context.to_hex();
        let epoch = self.actor.connection_epoch();
        let result = self.show_binding(pin.parent, expected.clone()).await
            .map_err(|_| BindError::managed_unverified())?;
        let data = result.data.as_ref().ok_or_else(BindError::managed_unverified)?;
        // `show` also accepts a session name, so check the returned row, not
        // just the exit code. The context form avoids splitting session IDs on `/`.
        if self.actor.connection_epoch() != epoch
            || result.exit_code != 0
            || data.get("live").and_then(serde_json::Value::as_bool) != Some(true)
            || data.get("context_id").and_then(serde_json::Value::as_str) != Some(expected.as_str())
            || data.get("agent").and_then(serde_json::Value::as_str) != Some(pin.agent.as_str())
            || data.get("session_id").and_then(serde_json::Value::as_str) != Some(pin.session.as_str())
            || !data.get("subagent_id").is_some_and(serde_json::Value::is_null)
        {
            return Err(BindError::managed_unverified());
        }
        Self::bound_from(data).map_err(|_| BindError::managed_unverified())
    }

    async fn show_binding(&self, from: ContextId, target: String) -> Result<KjExecutionResult, CallError> {
        let argv = vec!["session".to_string(), "show".to_string(), target];
        self.actor.execute_kj_quiet(from, argv).await
    }

    /// What the kernel holds for a session this connection has not cached:
    /// `None` when it was never bound, else its context if still live.
    pub(crate) async fn kernel_session(&self, agent: &str, session_id: &str) -> Result<Option<Option<Bound>>, String> {
        Ok(self.kernel_bindings(agent, session_id).await?.map(|(top, _)| top))
    }

    /// The session's live bindings as the kernel holds them: its top-level
    /// context when live, and its live subagents'. `None` when the kernel
    /// has no binding for the session.
    async fn kernel_bindings(&self, agent: &str, session_id: &str) -> Result<Option<(Option<Bound>, Vec<Bound>)>, String> {
        let contexts = self.actor.list_contexts().await.map_err(|e| format!("could not list contexts: {e}"))?;
        let from = kaijutsu_client::choose_parent(self.parent.as_deref(), &contexts)?;
        let result = self.show_binding(from.context_id, format!("{agent}/{session_id}"))
            .await.map_err(|e| format!("kj session show failed: {e}"))?;
        if result.exit_code != 0 {
            let detail = if result.stderr.trim().is_empty() { &result.stdout } else { &result.stderr };
            if detail.contains("no binding") {
                return Ok(None);
            }
            return Err(format!("kj session show refused: {}", detail.trim()));
        }
        let data = result.data.ok_or("kj session show succeeded without data")?;
        let live = |v: &serde_json::Value| -> Result<Option<Bound>, String> {
            if v.get("live").and_then(serde_json::Value::as_bool) != Some(true) {
                return Ok(None);
            }
            Self::bound_from(v).map(Some).map_err(|e| e.message)
        };
        let top = live(&data)?;
        let mut children = Vec::new();
        for child in data.get("subagents").and_then(serde_json::Value::as_array).into_iter().flatten() {
            children.extend(live(child)?);
        }
        Ok(Some((top, children)))
    }

    /// Run `kj session attach` for a top-level session from the parent
    /// `--parent`/`KAIJUTSU_PARENT` names, or the kernel's only root console.
    async fn attach_session(&self, agent: &str, session_id: &str) -> Result<Bound, BindError> {
        let contexts = self
            .actor
            .list_contexts()
            .await
            .map_err(|e| BindError::new(format!("could not list contexts: {e}")))?;
        let parent = kaijutsu_client::choose_parent(self.parent.as_deref(), &contexts).map_err(BindError::new)?;
        if parent.source == ParentSource::OnlyRoot {
            tracing::warn!(parent = %parent.label, "no parent named; binding under the kernel's only root context");
        }
        let host = hostname::get().ok().and_then(|h| h.into_string().ok());
        let cwd = client_cwd();
        let attach = SessionAttach {
            agent,
            session: session_id,
            character: self.character.as_deref(),
            cwd: cwd.as_deref(),
            host: host.as_deref(),
            ..Default::default()
        };
        let attached = self.run_attach(parent.context_id, &attach).await?;
        let bound = Self::bound_of(attached.clone());
        if let Some(refused) = &attached.cwd_refused {
            tracing::warn!(
                context_id = %bound.context_id,
                refused,
                "the kernel refused this directory as the context's cwd; set one with `kj context set . --cwd DIR`",
            );
        }
        if let Some(previous) = attached.previous {
            tracing::info!(context_id = %bound.context_id, previous = %previous, "the session's earlier context was dead; bound a fresh one");
        }
        tracing::info!(context_id = %bound.context_id, label = %bound.label, session_id, "bound session");
        Ok(bound)
    }

    /// Run one attach from `from`. A gate hold is an error naming the ask,
    /// never a retry here.
    async fn run_attach(&self, from: ContextId, attach: &SessionAttach<'_>) -> Result<AttachedSession, BindError> {
        self.actor.attach_session(from, attach).await.map_err(|e| {
            let ask_id = e.ask_id().map(str::to_owned);
            let message = match &e {
                AttachError::Held { .. } => format!("{e}; it runs again on the next event once allowed"),
                _ => e.to_string(),
            };
            tracing::error!(?ask_id, "{message}");
            BindError { message, ask_id }
        })
    }

    fn bound_of(attached: AttachedSession) -> Bound {
        Bound { context_id: attached.context_id, label: attached.label, mirrored: attached.mirrored }
    }

    fn bound_from(data: &serde_json::Value) -> Result<Bound, BindError> {
        let id = data
            .get("context_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| BindError::new("kj session attach returned no context_id"))?;
        let context_id = ContextId::parse(id)
            .map_err(|e| BindError::new(format!("kj session attach returned an invalid context_id '{id}': {e}")))?;
        let label = data.get("label").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
        Ok(Bound { context_id, label, mirrored: Mirrored::Unsupported })
    }

    /// Make `top` the context this connection acts in: join it, publish it
    /// as the joined context, and attach as the peer `mcp/<label>`. A no-op
    /// when it already is.
    async fn activate(&self, top: &Bound) -> Result<(), BindError> {
        if self.joined.read().await.as_ref().is_some_and(|joined| joined.context_id == top.context_id) {
            return Ok(());
        }
        self.actor
            .join_context(top.context_id)
            .await
            .map_err(|e| BindError::new(format!("could not join context {}: {e}", top.context_id.short())))?;
        crate::finish_join(self, top.context_id, top.label.clone()).await;
        self.attach_peer(&top.label).await;
        Ok(())
    }

    /// Attach as a peer so the kernel's peer registry, and anything rendering
    /// who is at the table, sees this session. Ambient, never load-bearing: a
    /// failure is logged. Re-attaching with the same `(nick, instance)`
    /// replaces the registration in place.
    async fn attach_peer(&self, label: &str) {
        let nick = crate::peer_nick_for_label(label);
        let config = PeerConfig { nick: nick.clone(), instance: crate::mcp_peer_instance().to_string() };
        match self.actor.attach_peer(config).await {
            Ok(info) => tracing::info!(nick = %info.nick, "MCP session attached as peer"),
            Err(e) => tracing::warn!(nick = %nick, "peer attach failed (non-fatal): {e}"),
        }
    }
}

/// The session id Claude Code recorded for its process `host_pid`, from
/// `<sessions_dir>/<host_pid>.json`. Refused unless the pid still belongs to
/// the process that wrote the descriptor, since a reused pid would name
/// another session.
pub fn host_session_id(sessions_dir: &Path, host_pid: u32) -> Result<String, String> {
    let scan = claude_code_peer::scan_sessions_dir(sessions_dir)
        .map_err(|e| format!("could not read Claude Code's session registry: {e}"))?;
    let session = scan
        .sessions
        .iter()
        .find(|session| session.descriptor.pid == host_pid)
        .ok_or_else(|| {
            format!("no Claude Code session descriptor for pid {host_pid} in {}", sessions_dir.display())
        })?;
    if session.reachable != claude_code_peer::Reachable::Alive {
        return Err(format!(
            "Claude Code's descriptor for pid {host_pid} is {}; refusing to trust its session id",
            session.reachable.label()
        ));
    }
    Ok(session.descriptor.session_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_made_on_an_earlier_connection_are_forgotten() {
        let mut state = SessionBindings::default();
        let key = Key { agent: "claude-code".into(), session_id: "s".into(), subagent_id: None };
        state.sync_epoch(1);
        state.bound.insert(key.clone(), Bound { context_id: ContextId::new(), label: "l".into(), mirrored: Mirrored::Unsupported });
        state.sync_epoch(1);
        assert!(state.bound.contains_key(&key), "the same connection keeps its bindings");
        state.sync_epoch(2);
        assert!(state.bound.is_empty(), "a reconnect drops them so the next call attaches again");
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("kj-mcp-sessions-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Field 22 of `/proc/<pid>/stat`, which Claude Code records as `procStart`.
    fn proc_start(pid: u32) -> String {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let after_comm = &stat[stat.rfind(')').unwrap() + 2..];
        after_comm.split(' ').nth(19).unwrap().to_string()
    }

    fn descriptor(pid: u32, proc_start: &str, session_id: &str) -> String {
        format!(
            r#"{{"pid":{pid},"sessionId":"{session_id}","cwd":"/work","procStart":"{proc_start}","version":"2.1.233","peerProtocol":1,"messagingSocketPath":"/run/user/1000/cc-socks/{pid}.sock","status":"idle"}}"#
        )
    }

    /// Falsified by dropping the liveness check: a reused pid would answer
    /// with a dead session's id.
    #[test]
    fn the_descriptor_names_the_session_only_while_its_process_lives() {
        let pid = std::process::id();
        let dir = scratch_dir("descriptor");
        std::fs::write(dir.join(format!("{pid}.json")), descriptor(pid, &proc_start(pid), "sid-live")).unwrap();
        assert_eq!(host_session_id(&dir, pid).unwrap(), "sid-live");

        std::fs::write(dir.join(format!("{pid}.json")), descriptor(pid, "1", "sid-reused")).unwrap();
        let refused = host_session_id(&dir, pid).unwrap_err();
        assert!(refused.contains("refusing"), "{refused}");

        let missing = host_session_id(&dir, pid + 1).unwrap_err();
        assert!(missing.contains("no Claude Code session descriptor"), "{missing}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
