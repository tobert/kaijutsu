//! Live interactive surface session registry: the `kaijutsu-surface` sessions
//! `kj surface` reaches (music-stand tablets, wall displays, control pads).
//!
//! Mirrors [`crate::xr_registry::XrRegistry`]: each attached surface registers a
//! bounded `mpsc::Sender<SurfaceCommandRequest>` forwarded to its server-side
//! `LocalSet` `surface.capnp:SurfaceClient` capability, and receives an RAII
//! [`SurfaceAttachGuard`] that unregisters on disconnect so stale teardowns
//! never remove a newer attach.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kaijutsu_types::{
    ContextId, PrincipalId, SessionId, SurfaceCommand, SurfaceCommandReply, SurfaceHello,
    SurfaceKind, SurfaceState,
};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

/// Maximum number of temporary aliases kept per attached surface.
pub const MAX_ALIASES_PER_SURFACE: usize = 16;
const MAX_DISPLAY_TEXT_LEN: usize = 120;

fn sanitize_single_line(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_len)
        .collect()
}

fn sanitize_opt_line(raw: Option<String>, max_len: usize) -> Option<String> {
    raw.and_then(|s| {
        let c = sanitize_single_line(&s, max_len);
        if c.is_empty() { None } else { Some(c) }
    })
}

fn sanitize_state(mut state: SurfaceState) -> SurfaceState {
    state.context_id = sanitize_opt_line(state.context_id, 64);
    state.context_label = sanitize_opt_line(state.context_label, MAX_DISPLAY_TEXT_LEN);
    state.active_chart_key = sanitize_opt_line(state.active_chart_key, 96);
    state.active_chart_title = sanitize_opt_line(state.active_chart_title, MAX_DISPLAY_TEXT_LEN);
    state.active_part = sanitize_opt_line(state.active_part, 64);
    state.battery_pct = if state.battery_pct < 0 {
        -1
    } else {
        state.battery_pct.min(100)
    };
    state
}

/// A kernel-to-surface request bridged to `surface.capnp:SurfaceClient`.
#[derive(Debug)]
pub enum SurfaceCommandRequest {
    Apply {
        cue_id: String,
        command: SurfaceCommand,
        source_context: Option<ContextId>,
        caller_principal: PrincipalId,
        reply: oneshot::Sender<SurfaceCommandReply>,
    },
    Inspect {
        reply: oneshot::Sender<Result<SurfaceState, String>>,
    },
}

/// Metadata and latest state snapshot for one attached `kaijutsu-surface` session.
#[derive(Debug, Clone, Serialize)]
pub struct SurfaceSessionInfo {
    pub session_id: SessionId,
    pub principal: PrincipalId,
    /// Owning person for this surface (`Some(principal)` for `KeyRole::User`,
    /// or `enrolled_owner` for an enrolled `KeyRole::Device`).
    pub owner_principal: Option<PrincipalId>,
    /// Enrolled SSH key comment/nickname from `auth.db` (e.g. `(stand-1 HA2N5V0B)`).
    pub key_comment: Option<String>,
    /// Enrolled SSH key SHA256 fingerprint.
    pub fingerprint: String,
    pub instance: String,
    pub kind: SurfaceKind,
    pub label: String,
    /// Temporary aliases (e.g. `["trombone 1", "Keegan", "stand 4"]`).
    pub aliases: Vec<String>,
    pub state: SurfaceState,
    pub attached_at: u64,
    pub attach_id: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResolveTargetError {
    NotFound(String),
    Ambiguous {
        query: String,
        matches: Vec<String>,
    },
}

impl std::fmt::Display for ResolveTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(q) => write!(
                f,
                "no authorized surface matches '{q}' (use `kj surface list` to see connected surfaces)"
            ),
            Self::Ambiguous { query, matches } => write!(
                f,
                "target '{query}' is ambiguous; matches: {}",
                matches.join(", ")
            ),
        }
    }
}

fn sanitize_aliases(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let cleaned = sanitize_single_line(&item, 48);
        if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("all") || cleaned == "*" {
            continue;
        }
        if out.iter().any(|existing| existing.eq_ignore_ascii_case(&cleaned)) {
            continue;
        }
        out.push(cleaned);
        if out.len() >= MAX_ALIASES_PER_SURFACE {
            break;
        }
    }
    out
}

#[derive(Default)]
pub struct SurfaceRegistry {
    sessions: HashMap<u64, (SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)>,
    next_attach: u64,
}

impl SurfaceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an attached surface session and return its metadata (including
    /// the unique `attach_id` used to detach cleanly on disconnect).
    #[allow(clippy::too_many_arguments)]
    pub fn attach(
        &mut self,
        session_id: SessionId,
        principal: PrincipalId,
        owner_principal: Option<PrincipalId>,
        key_comment: Option<String>,
        fingerprint: impl Into<String>,
        hello: SurfaceHello,
        sender: mpsc::Sender<SurfaceCommandRequest>,
    ) -> SurfaceSessionInfo {
        self.next_attach += 1;
        let fingerprint = fingerprint.into();
        let raw_instance = sanitize_single_line(&hello.instance, 64);
        let instance = if raw_instance.is_empty() {
            format!("surface-{}", session_id.short())
        } else {
            raw_instance
        };
        let raw_label = sanitize_single_line(&hello.label, MAX_DISPLAY_TEXT_LEN);
        let label = if raw_label.is_empty() {
            instance.clone()
        } else {
            raw_label
        };

        // Evict any stale attachment for the same enrolled key + instance so a
        // reconnecting tablet never causes ambiguous duplicate entries.
        self.sessions.retain(|_, (existing, _)| {
            !(existing.fingerprint == fingerprint
                && existing.instance.eq_ignore_ascii_case(&instance))
        });

        let info = SurfaceSessionInfo {
            session_id,
            principal,
            owner_principal,
            key_comment: sanitize_opt_line(key_comment, MAX_DISPLAY_TEXT_LEN),
            fingerprint,
            instance,
            kind: hello.kind,
            label,
            aliases: sanitize_aliases(hello.initial_aliases),
            state: sanitize_state(hello.initial_state),
            attached_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            attach_id: self.next_attach,
        };
        self.sessions.insert(info.attach_id, (info.clone(), sender));
        info
    }

    /// Detach `attach_id` if still registered.
    pub fn detach(&mut self, attach_id: u64) -> bool {
        self.sessions.remove(&attach_id).is_some()
    }

    /// Update the cached state snapshot for `attach_id`.
    pub fn update_state(&mut self, attach_id: u64, state: SurfaceState) -> bool {
        if let Some((info, _)) = self.sessions.get_mut(&attach_id) {
            info.state = sanitize_state(state);
            true
        } else {
            false
        }
    }

    /// Replace all temporary aliases on `attach_id`.
    pub fn set_aliases(&mut self, attach_id: u64, aliases: Vec<String>) -> Option<Vec<String>> {
        let (info, _) = self.sessions.get_mut(&attach_id)?;
        info.aliases = sanitize_aliases(aliases);
        Some(info.aliases.clone())
    }

    /// Add one or more temporary aliases to `attach_id` (deduplicated case-insensitively).
    pub fn add_aliases(&mut self, attach_id: u64, aliases: &[String]) -> Option<Vec<String>> {
        let (info, _) = self.sessions.get_mut(&attach_id)?;
        let mut combined = info.aliases.clone();
        combined.extend(aliases.iter().cloned());
        info.aliases = sanitize_aliases(combined);
        Some(info.aliases.clone())
    }

    /// Remove one temporary alias (case-insensitive) from `attach_id`.
    pub fn remove_alias(&mut self, attach_id: u64, alias: &str) -> Option<(bool, Vec<String>)> {
        let (info, _) = self.sessions.get_mut(&attach_id)?;
        let target = alias.trim();
        let before = info.aliases.len();
        info.aliases.retain(|a| !a.eq_ignore_ascii_case(target));
        let removed = info.aliases.len() < before;
        Some((removed, info.aliases.clone()))
    }

    /// Clear all temporary aliases on `attach_id`.
    pub fn clear_aliases(&mut self, attach_id: u64) -> bool {
        if let Some((info, _)) = self.sessions.get_mut(&attach_id) {
            info.aliases.clear();
            true
        } else {
            false
        }
    }

    pub fn get(&self, attach_id: u64) -> Option<SurfaceSessionInfo> {
        self.sessions.get(&attach_id).map(|(info, _)| info.clone())
    }

    pub fn count(&self) -> usize {
        self.sessions.len()
    }

    fn is_eligible(
        info: &SurfaceSessionInfo,
        _source_ctx: Option<ContextId>,
        caller_principal: PrincipalId,
        source_owner: Option<PrincipalId>,
        _source_is_public: bool,
    ) -> bool {
        if info.principal == caller_principal
            || info.owner_principal == Some(caller_principal)
        {
            return true;
        }
        if let Some(owner) = source_owner
            && (info.owner_principal == Some(owner) || info.principal == owner)
        {
            return true;
        }
        false
    }

    /// List all live surfaces the caller is authorized to see, newest first.
    pub fn list_authorized(
        &self,
        source_ctx: Option<ContextId>,
        caller_principal: PrincipalId,
        source_owner: Option<PrincipalId>,
        source_is_public: bool,
    ) -> Vec<SurfaceSessionInfo> {
        let mut out: Vec<SurfaceSessionInfo> = self
            .sessions
            .values()
            .filter(|(info, s)| {
                !s.is_closed()
                    && Self::is_eligible(
                        info,
                        source_ctx,
                        caller_principal,
                        source_owner,
                        source_is_public,
                    )
            })
            .map(|(info, _)| info.clone())
            .collect();
        out.sort_by(|a, b| a.instance.cmp(&b.instance).then(b.attach_id.cmp(&a.attach_id)));
        out
    }

    /// Resolve all live authorized surfaces (for `--all` fan-out).
    pub fn all_authorized_senders(
        &self,
        source_ctx: Option<ContextId>,
        caller_principal: PrincipalId,
        source_owner: Option<PrincipalId>,
        source_is_public: bool,
    ) -> Vec<(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)> {
        let mut out: Vec<(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)> = self
            .sessions
            .values()
            .filter(|(info, s)| {
                !s.is_closed()
                    && Self::is_eligible(
                        info,
                        source_ctx,
                        caller_principal,
                        source_owner,
                        source_is_public,
                    )
            })
            .map(|(info, s)| (info.clone(), s.clone()))
            .collect();
        out.sort_by(|a, b| a.0.instance.cmp(&b.0.instance).then(b.0.attach_id.cmp(&a.0.attach_id)));
        out
    }

    /// Resolve one authorized surface by instance, alias, label, or key comment
    /// (case-insensitive). Exact matches win over substring matches on `key_comment`;
    /// multiple matches return [`ResolveTargetError::Ambiguous`].
    pub fn resolve_one(
        &self,
        query: &str,
        source_ctx: Option<ContextId>,
        caller_principal: PrincipalId,
        source_owner: Option<PrincipalId>,
        source_is_public: bool,
    ) -> Result<(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>), ResolveTargetError> {
        let q = query.trim();
        if q.is_empty() {
            return Err(ResolveTargetError::NotFound(query.to_string()));
        }
        let q_lower = q.to_ascii_lowercase();

        let eligible: Vec<&(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)> = self
            .sessions
            .values()
            .filter(|(info, s)| {
                !s.is_closed()
                    && Self::is_eligible(
                        info,
                        source_ctx,
                        caller_principal,
                        source_owner,
                        source_is_public,
                    )
            })
            .collect();

        // 1. Exact case-insensitive match on instance, alias, key_comment, or label.
        let exact: Vec<&(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)> = eligible
            .iter()
            .copied()
            .filter(|(info, _)| {
                info.instance.eq_ignore_ascii_case(q)
                    || info.aliases.iter().any(|a| a.eq_ignore_ascii_case(q))
                    || info.key_comment.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(q))
                    || info.label.eq_ignore_ascii_case(q)
            })
            .collect();

        if exact.len() == 1 {
            return Ok((exact[0].0.clone(), exact[0].1.clone()));
        }
        if exact.len() > 1 {
            let mut names: Vec<String> = exact
                .iter()
                .map(|(i, _)| format!("{} (#{})", i.instance, i.attach_id))
                .collect();
            names.sort();
            return Err(ResolveTargetError::Ambiguous {
                query: q.to_string(),
                matches: names,
            });
        }

        // 2. Substring fallback on key_comment or instance (e.g. "stand-4" inside
        //    "lenovo-idea-tab-pro-kaijutsu (stand-4 HA24VKCH)").
        let partial: Vec<&(SurfaceSessionInfo, mpsc::Sender<SurfaceCommandRequest>)> = eligible
            .iter()
            .copied()
            .filter(|(info, _)| {
                info.instance.to_ascii_lowercase().contains(&q_lower)
                    || info
                        .key_comment
                        .as_deref()
                        .is_some_and(|c| c.to_ascii_lowercase().contains(&q_lower))
            })
            .collect();

        if partial.len() == 1 {
            return Ok((partial[0].0.clone(), partial[0].1.clone()));
        }
        if partial.len() > 1 {
            let mut names: Vec<String> = partial
                .iter()
                .map(|(i, _)| format!("{} (#{})", i.instance, i.attach_id))
                .collect();
            names.sort();
            return Err(ResolveTargetError::Ambiguous {
                query: q.to_string(),
                matches: names,
            });
        }

        Err(ResolveTargetError::NotFound(q.to_string()))
    }
}

/// RAII drop guard that removes a surface registration on disconnect.
pub struct SurfaceAttachGuard {
    kernel: Arc<crate::Kernel>,
    attach_id: u64,
}

impl SurfaceAttachGuard {
    pub fn new(kernel: Arc<crate::Kernel>, attach_id: u64) -> Self {
        Self { kernel, attach_id }
    }

    pub fn attach_id(&self) -> u64 {
        self.attach_id
    }
}

impl Drop for SurfaceAttachGuard {
    fn drop(&mut self) {
        self.kernel.surface_registry().write().detach(self.attach_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(instance: &str, aliases: &[&str]) -> SurfaceHello {
        SurfaceHello {
            instance: instance.into(),
            kind: SurfaceKind::Stand,
            label: "Lenovo TB373FU".into(),
            initial_aliases: aliases.iter().map(|s| (*s).into()).collect(),
            initial_state: SurfaceState::default(),
        }
    }

    #[test]
    fn multi_alias_and_key_comment_resolution_with_isolation() {
        let mut reg = SurfaceRegistry::new();
        let (tx1, _rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);
        let (tx_bob, _rx_bob) = mpsc::channel(4);

        let ann = PrincipalId::new();
        let bob = PrincipalId::new();
        let dev1 = PrincipalId::new();
        let dev2 = PrincipalId::new();

        let s1 = reg.attach(
            SessionId::new(),
            dev1,
            Some(ann),
            Some("lenovo-idea-tab-pro-kaijutsu (stand-4 HA24VKCH)".into()),
            "SHA256:aaa",
            hello("HA24VKCH", &["trombone 1", "Keegan", "stand 4"]),
            tx1,
        );
        let s2 = reg.attach(
            SessionId::new(),
            dev2,
            Some(ann),
            Some("lenovo-idea-tab-plus-kaijutsu (stand-2 HA2LYALQ)".into()),
            "SHA256:bbb",
            hello("HA2LYALQ", &["bass"]),
            tx2,
        );
        let _bob_s = reg.attach(
            SessionId::new(),
            bob,
            Some(bob),
            Some("bob-tablet".into()),
            "SHA256:ccc",
            hello("BOB1", &["Keegan"]),
            tx_bob,
        );

        // Ann resolves s1 by any of its temporary aliases or key comment token.
        for q in ["trombone 1", "keegan", "STAND 4", "stand-4", "HA24VKCH"] {
            let (found, _) = reg.resolve_one(q, None, ann, Some(ann), false).unwrap();
            assert_eq!(found.attach_id, s1.attach_id, "query={q}");
        }

        // Adding a duplicate alias onto s2 makes "Keegan" ambiguous rather than guessing.
        reg.add_aliases(s2.attach_id, &["Keegan".into()]);
        let err = reg.resolve_one("Keegan", None, ann, Some(ann), false).unwrap_err();
        assert!(matches!(err, ResolveTargetError::Ambiguous { .. }));

        // Removing the duplicate restores unambiguous resolution.
        let (removed, _) = reg.remove_alias(s2.attach_id, "keegan").unwrap();
        assert!(removed);
        assert_eq!(
            reg.resolve_one("Keegan", None, ann, Some(ann), false).unwrap().0.attach_id,
            s1.attach_id
        );

        // Bob never sees Ann's stands; resolves only his own.
        assert_eq!(
            reg.list_authorized(None, bob, Some(bob), false).len(),
            1
        );
        assert_eq!(
            reg.resolve_one("Keegan", None, bob, Some(bob), false).unwrap().0.instance,
            "BOB1"
        );
    }
}
