//! Peer registry: named RPC participants attached to the kernel.
//!
//! Peers are the Bevy app, TUI, MCP servers, and any other clients that
//! announce themselves on the roster. A peer is presence only: the kernel
//! holds no callback into it and never invokes it. (The audio daemon's request
//! channel is `audio_nodes`; the editor pop-up rides the editor feed.)
//!
//! A nick belongs to the principal that holds it. An attach under a held nick
//! by a different principal is refused, and only the owner detaches it. The
//! same principal re-attaching a key replaces its own entry.
//!
//! Every attach mints an attach token. The connection that attached a peer
//! detaches it by that token when the connection drops, so a registration
//! never outlives its connection and a reconnect that already replaced the
//! entry is never clobbered by the old connection's teardown.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kaijutsu_types::PrincipalId;

/// Configuration for attaching a peer.
#[derive(Debug, Clone, Default)]
pub struct PeerConfig {
    /// Stable address / role (e.g. "kaijutsu-app"). Shared across every window
    /// of the same kind — NOT unique per peer.
    pub nick: String,
    /// Unique-per-peer-process token (a UUID the app mints once at startup), so
    /// two windows of the same `nick` coexist instead of clobbering. Empty
    /// falls back to `nick` as the key — preserving single-peer behaviour for
    /// callers that don't (yet) supply one.
    pub instance: String,
    /// The peer's authenticated principal, **stamped server-side** from the
    /// connection (never trusted from the client). It owns the nick: only the
    /// same principal may attach or detach under it.
    pub principal: Option<PrincipalId>,
}

/// Nick prefix reserved for audio nodes: only `attachAudioNode` holds one,
/// since `kj audio` selects a node by its nick.
pub const AUDIO_NICK_PREFIX: &str = "audio/";

/// Nick prefix reserved for 1:1 sidecar drivers (`driver/<full-32-hex-context-id>`).
pub const DRIVER_NICK_PREFIX: &str = "driver/";

/// The registry key for a peer: its unique `instance`, or `nick` when no
/// instance was supplied (single-peer back-compat). Public so the server can
/// derive the same key a peer was attached under (to detach it when the
/// connection drops) without duplicating the rule.
pub fn peer_key(nick: &str, instance: &str) -> String {
    if instance.is_empty() {
        nick.to_string()
    } else {
        instance.to_string()
    }
}

/// Information about an attached peer.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub nick: String,
    pub instance: String,
    pub principal: Option<PrincipalId>,
    /// Unix timestamp ms when the peer attached.
    pub attached_at: u64,
    /// Token minted by [`PeerRegistry::attach`], unique per attach. The
    /// attaching connection passes it back to
    /// [`PeerRegistry::detach_attachment`] on drop; a mismatch means the entry
    /// was replaced by a newer attach and must be left alone. `0` = never
    /// attached to a registry.
    pub attach_id: u64,
}

impl PeerInfo {
    pub fn from_config(config: PeerConfig) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        Self {
            nick: config.nick,
            instance: config.instance,
            principal: config.principal,
            attached_at: now,
            attach_id: 0,
        }
    }

    /// The registry key this peer is stored under.
    fn key(&self) -> String {
        peer_key(&self.nick, &self.instance)
    }
}

// ── Peer Registry ───────────────────────────────────────────────────────────

/// Registry for tracking attached peers.
#[derive(Default)]
pub struct PeerRegistry {
    /// Attached peers by registry key ([`peer_key`]).
    peers: HashMap<String, PeerInfo>,
    /// The next attach token. Starts at 1 so `0` always means "unattached".
    next_attach: u64,
}

impl PeerRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a peer to this registry, keyed by its [`peer_key`] (unique
    /// `instance`, or `nick` when none was supplied).
    ///
    /// Refused when another principal already holds `nick`. If the same key
    /// already exists (a reconnect of the *same* peer) the entry is replaced.
    /// A *different* instance of the same nick from the same principal — e.g.
    /// a second app window — gets its own entry and coexists.
    pub fn attach(&mut self, config: PeerConfig) -> Result<PeerInfo, PeerError> {
        if config.nick.starts_with(AUDIO_NICK_PREFIX) {
            return Err(PeerError::ReservedNick { nick: config.nick });
        }
        self.attach_unreserved(config)
    }

    /// [`Self::attach`] without the reserved-prefix refusal, for the roster
    /// entry an audio node's attach makes. Not reachable from a client's
    /// `attachPeer`.
    pub fn attach_audio_presence(&mut self, config: PeerConfig) -> Result<PeerInfo, PeerError> {
        self.attach_unreserved(config)
    }

    fn attach_unreserved(&mut self, config: PeerConfig) -> Result<PeerInfo, PeerError> {
        if let Some(holder) = self
            .peers
            .values()
            .find(|p| p.nick == config.nick && p.principal != config.principal)
        {
            return Err(PeerError::NickHeld {
                nick: config.nick,
                holder: holder.principal,
            });
        }
        let key = peer_key(&config.nick, &config.instance);
        // An instance-less key is the nick, so an instance equal to another
        // peer's nick (or instance) would overwrite that peer. Only the same
        // principal and nick may replace an entry.
        if let Some(held) = self.peers.get(&key)
            && (held.principal != config.principal || held.nick != config.nick)
        {
            return Err(PeerError::KeyHeld { key });
        }
        if self.peers.contains_key(&key) {
            tracing::info!(
                nick = %config.nick, key = %key,
                "Peer re-attaching (replacing previous registration)",
            );
        }

        let mut info = PeerInfo::from_config(config);
        self.next_attach += 1;
        info.attach_id = self.next_attach;
        self.peers.insert(key, info.clone());
        Ok(info)
    }

    /// Detach a peer by its registry key (`instance`, or `nick` for an
    /// instance-less peer). Returns the removed peer if present. Test
    /// teardown; callers acting for a principal use [`Self::detach_owned`].
    #[cfg(test)]
    pub fn detach(&mut self, key: &str) -> Option<PeerInfo> {
        self.peers.remove(key)
    }

    /// Remove the roster entry of `nick`'s `key` regardless of its attach
    /// token, when a newer attach of the same node displaced that instance.
    pub fn detach_instance(&mut self, nick: &str, key: &str) -> bool {
        if self.peers.get(key).is_some_and(|p| p.nick == nick) {
            self.peers.remove(key);
            return true;
        }
        false
    }

    /// Detach every peer under `nick` on behalf of `principal`. Refused when
    /// any of them belongs to another principal; nothing is removed then.
    pub fn detach_owned(
        &mut self,
        nick: &str,
        principal: PrincipalId,
    ) -> Result<Vec<PeerInfo>, PeerError> {
        if nick.starts_with(AUDIO_NICK_PREFIX) {
            return Err(PeerError::ReservedNick { nick: nick.to_string() });
        }
        if self
            .peers
            .values()
            .any(|p| p.nick == nick && p.principal != Some(principal))
        {
            return Err(PeerError::NotOwner { nick: nick.to_string() });
        }
        let keys: Vec<String> = self
            .peers
            .values()
            .filter(|p| p.nick == nick)
            .map(|p| p.key())
            .collect();
        Ok(keys.iter().filter_map(|k| self.peers.remove(k)).collect())
    }

    /// Detach a peer by key **only if it still carries `attach_id`**. This is
    /// the attaching connection's teardown: when a re-attach has already
    /// replaced the entry under this key (same nick, or a reconnect reusing
    /// an instance), the old connection must not remove the new owner's
    /// registration — the token differs, so it is a no-op. Returns whether it
    /// removed the entry.
    pub fn detach_attachment(&mut self, key: &str, attach_id: u64) -> bool {
        let is_mine = self
            .peers
            .get(key)
            .is_some_and(|p| p.attach_id == attach_id);
        if is_mine {
            self.peers.remove(key);
        }
        is_mine
    }

    /// Get a peer by its registry key.
    #[cfg(test)]
    pub fn get(&self, key: &str) -> Option<&PeerInfo> {
        self.peers.get(key)
    }

    /// List all attached peers.
    pub fn list(&self) -> Vec<&PeerInfo> {
        self.peers.values().collect()
    }

    /// Number of attached peers.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.peers.len()
    }

    /// Check if a peer with this registry key is attached.
    #[cfg(test)]
    pub fn contains(&self, key: &str) -> bool {
        self.peers.contains_key(key)
    }
}

/// Errors that can occur in peer operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PeerError {
    /// Another principal holds this nick.
    #[error("nick '{nick}' is held by another principal; pick a different nick")]
    NickHeld {
        nick: String,
        holder: Option<PrincipalId>,
    },
    /// `audio/` nicks belong to audio nodes alone: attach through
    /// `attachAudioNode`, and end one by disconnecting its daemon.
    #[error("nick '{nick}' is reserved for audio nodes (attachAudioNode); disconnect the daemon to remove one")]
    ReservedNick { nick: String },
    /// Another principal or nick already holds this registry key.
    #[error("peer key '{key}' is held by another principal or nick; pick a different instance token")]
    KeyHeld { key: String },
    /// The caller does not own the nick it tried to detach.
    #[error("nick '{nick}' belongs to another principal; only its owner may detach it")]
    NotOwner { nick: String },
    /// A `driver/` nick did not name an attachable live client context.
    #[error("invalid driver target '{nick}': {reason}")]
    InvalidDriverTarget { nick: String, reason: String },
    /// Another driver instance already holds this context.
    #[error("context '{context}' is already held by another sidecar driver")]
    DriverHeld { context: String },
}

/// Shared peer registry (Arc-wrapped for async access).
pub type SharedPeerRegistry = Arc<tokio::sync::RwLock<PeerRegistry>>;

/// Create a new shared peer registry.
pub fn shared_peer_registry() -> SharedPeerRegistry {
    Arc::new(tokio::sync::RwLock::new(PeerRegistry::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Instance-less peer config (back-compat: keyed by nick).
    fn cfg(nick: &str) -> PeerConfig {
        PeerConfig {
            nick: nick.to_string(),
            ..Default::default()
        }
    }

    /// Per-instance peer config with a stamped principal.
    fn cfg_inst(nick: &str, instance: &str, principal: PrincipalId) -> PeerConfig {
        PeerConfig {
            nick: nick.to_string(),
            instance: instance.to_string(),
            principal: Some(principal),
        }
    }

    #[test]
    fn test_attach_detach() {
        let mut registry = PeerRegistry::new();

        let info = registry.attach(cfg("kaijutsu-app")).unwrap();
        assert_eq!(info.nick, "kaijutsu-app");

        // Re-attaching same nick (no instance) replaces the old registration
        let info2 = registry.attach(cfg("kaijutsu-app")).unwrap();
        assert_eq!(info2.nick, "kaijutsu-app");
        assert_eq!(registry.count(), 1);

        // Detach
        let detached = registry.detach("kaijutsu-app");
        assert!(detached.is_some());
        assert!(!registry.contains("kaijutsu-app"));
    }

    /// Two windows of the same nick from one principal COEXIST: the second
    /// does not evict the first.
    #[test]
    fn distinct_instances_of_one_nick_coexist() {
        let mut registry = PeerRegistry::new();
        let p = PrincipalId::new();
        registry.attach(cfg_inst("kaijutsu-app", "win-a", p)).unwrap();
        registry.attach(cfg_inst("kaijutsu-app", "win-b", p)).unwrap();
        assert_eq!(registry.count(), 2, "both windows must be registered");

        registry.detach("win-a");
        assert_eq!(registry.count(), 1);
        assert!(registry.contains("win-b"));
    }

    /// A nick belongs to the principal holding it.
    #[test]
    fn a_held_nick_refuses_another_principal() {
        let mut registry = PeerRegistry::new();
        let ann = PrincipalId::new();
        let other = PrincipalId::new();
        registry.attach(cfg_inst("kaijutsu-app", "ann-1", ann)).unwrap();

        let err = registry
            .attach(cfg_inst("kaijutsu-app", "other-1", other))
            .expect_err("a different principal must not attach under a held nick");
        assert!(matches!(err, PeerError::NickHeld { .. }), "{err}");
        assert_eq!(registry.count(), 1, "the refused attach registered nothing");

        // Once the owner is gone the nick is free again.
        registry.detach("ann-1");
        registry.attach(cfg_inst("kaijutsu-app", "other-1", other)).unwrap();
    }

    /// Only the owner detaches a nick; a refused detach removes nothing.
    #[test]
    fn detach_owned_is_owner_only() {
        let mut registry = PeerRegistry::new();
        let ann = PrincipalId::new();
        let other = PrincipalId::new();
        registry.attach(cfg_inst("kaijutsu-app", "ann-1", ann)).unwrap();
        registry.attach(cfg_inst("kaijutsu-app", "ann-2", ann)).unwrap();

        let err = registry.detach_owned("kaijutsu-app", other).expect_err("non-owner");
        assert!(matches!(err, PeerError::NotOwner { .. }), "{err}");
        assert_eq!(registry.count(), 2);

        let removed = registry.detach_owned("kaijutsu-app", ann).unwrap();
        assert_eq!(removed.len(), 2, "the owner detaches every window under the nick");
        assert_eq!(registry.count(), 0);
        assert!(registry.detach_owned("kaijutsu-app", other).unwrap().is_empty());
    }

    /// The re-attach-replace hazard: an old connection's teardown must not
    /// remove the entry a newer attach installed under the same key.
    #[test]
    fn detach_attachment_only_removes_its_own_registration() {
        let mut registry = PeerRegistry::new();
        let p = PrincipalId::new();
        let old = registry.attach(cfg_inst("kaijutsu-app", "win", p)).unwrap();
        // A reconnect reuses the same key, replacing the entry.
        let new = registry.attach(cfg_inst("kaijutsu-app", "win", p)).unwrap();
        assert_ne!(old.attach_id, new.attach_id, "every attach mints its own token");
        assert_ne!(new.attach_id, 0, "an attached peer never carries the unattached token");

        // The OLD connection's teardown must be a no-op (it's no longer the owner).
        assert!(!registry.detach_attachment("win", old.attach_id));
        assert!(
            registry.contains("win"),
            "new registration must survive the old connection's teardown"
        );
        // The NEW owner's teardown removes it.
        assert!(registry.detach_attachment("win", new.attach_id));
        assert!(!registry.contains("win"));
        // And a second teardown with the same token finds nothing.
        assert!(!registry.detach_attachment("win", new.attach_id));
    }
}
