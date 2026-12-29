//! Live XR headset session registry: the `kaijutsu-xr` sessions `kj xr` reaches.
//!
//! Mirrors [`crate::audio_nodes::AudioNodeRegistry`]: an attached headset
//! registers a bounded `mpsc::Sender<XrCommandRequest>` forwarded to its
//! server-side `LocalSet` `xr.capnp:Headset` capability, and receives an RAII
//! [`XrAttachGuard`] that unregisters on disconnect so stale teardown never
//! removes a newer attach.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kaijutsu_types::{ContextId, PrincipalId, SessionId, XrCommand, XrCommandReply, XrSceneState};
use tokio::sync::{mpsc, oneshot};

/// A kernel-to-headset request bridged to `xr.capnp:Headset`.
#[derive(Debug)]
pub enum XrCommandRequest {
    Apply {
        cue_id: String,
        command: XrCommand,
        source_context: Option<ContextId>,
        caller_principal: PrincipalId,
        reply: oneshot::Sender<XrCommandReply>,
    },
    Inspect {
        reply: oneshot::Sender<Result<XrSceneState, String>>,
    },
}

/// Metadata for one attached `kaijutsu-xr` headset session.
#[derive(Debug, Clone)]
pub struct XrSessionInfo {
    pub session_id: SessionId,
    pub principal: PrincipalId,
    /// Owning person for this headset (`Some(principal)` for `KeyRole::User`,
    /// or `enrolled_owner` for an enrolled `KeyRole::Device`).
    pub owner_principal: Option<PrincipalId>,
    pub instance: String,
    pub target_context: Option<ContextId>,
    pub attached_at: u64,
    pub attach_id: u64,
}

#[derive(Default)]
pub struct XrRegistry {
    sessions: HashMap<u64, (XrSessionInfo, mpsc::Sender<XrCommandRequest>)>,
    next_attach: u64,
}

impl XrRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an attached headset session and return its metadata (including
    /// the unique `attach_id` used to detach cleanly on disconnect).
    pub fn attach(
        &mut self,
        session_id: SessionId,
        principal: PrincipalId,
        owner_principal: Option<PrincipalId>,
        instance: impl Into<String>,
        target_context: Option<ContextId>,
        sender: mpsc::Sender<XrCommandRequest>,
    ) -> XrSessionInfo {
        self.next_attach += 1;
        let info = XrSessionInfo {
            session_id,
            principal,
            owner_principal,
            instance: instance.into(),
            target_context,
            attached_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            attach_id: self.next_attach,
        };
        self.sessions.insert(info.attach_id, (info.clone(), sender));
        info
    }

    /// Update the target context tracked for `attach_id`.
    pub fn set_target_context(&mut self, attach_id: u64, target_context: Option<ContextId>) -> bool {
        if let Some((info, _)) = self.sessions.get_mut(&attach_id) {
            info.target_context = target_context;
            true
        } else {
            false
        }
    }

    /// Detach `attach_id` if still registered.
    pub fn detach(&mut self, attach_id: u64) -> bool {
        self.sessions.remove(&attach_id).is_some()
    }

    /// Look up one session's metadata by `attach_id`.
    pub fn get(&self, attach_id: u64) -> Option<XrSessionInfo> {
        self.sessions.get(&attach_id).map(|(info, _)| info.clone())
    }

    /// Return the most recently attached live headset session authorized for
    /// `source_ctx` / `caller_principal` (preferring an exact `target_context`
    /// match). Never blindly falls back to an unrelated principal's headset.
    pub fn authorized_sender(
        &self,
        source_ctx: Option<ContextId>,
        caller_principal: PrincipalId,
        source_owner: Option<PrincipalId>,
        source_is_public: bool,
    ) -> Option<(XrSessionInfo, mpsc::Sender<XrCommandRequest>)> {
        let is_eligible = |info: &XrSessionInfo| -> bool {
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
            if source_is_public && source_ctx.is_some() && info.target_context == source_ctx {
                return true;
            }
            false
        };

        if let Some(ctx) = source_ctx
            && let Some((info, sender)) = self
                .sessions
                .values()
                .filter(|(info, s)| {
                    !s.is_closed() && info.target_context == Some(ctx) && is_eligible(info)
                })
                .max_by_key(|(info, _)| info.attach_id)
        {
            return Some((info.clone(), sender.clone()));
        }
        self.sessions
            .values()
            .filter(|(info, s)| !s.is_closed() && is_eligible(info))
            .max_by_key(|(info, _)| info.attach_id)
            .map(|(info, s)| (info.clone(), s.clone()))
    }

    /// Snapshot all live attached headset sessions, newest first.
    pub fn list(&self) -> Vec<XrSessionInfo> {
        let mut out: Vec<XrSessionInfo> = self
            .sessions
            .values()
            .filter(|(_, s)| !s.is_closed())
            .map(|(info, _)| info.clone())
            .collect();
        out.sort_by(|a, b| b.attach_id.cmp(&a.attach_id));
        out
    }

    pub fn count(&self) -> usize {
        self.sessions.len()
    }
}

/// RAII drop guard that removes an XR headset registration on disconnect.
pub struct XrAttachGuard {
    kernel: Arc<crate::Kernel>,
    attach_id: u64,
}

impl XrAttachGuard {
    pub fn new(kernel: Arc<crate::Kernel>, attach_id: u64) -> Self {
        Self { kernel, attach_id }
    }

    pub fn attach_id(&self) -> u64 {
        self.attach_id
    }
}

impl Drop for XrAttachGuard {
    fn drop(&mut self) {
        self.kernel.xr_registry().write().detach(self.attach_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_prefer_newest_and_detach_by_id() {
        let mut reg = XrRegistry::new();
        let (tx1, _rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);
        let ctx_a = ContextId::new();
        let ctx_b = ContextId::new();
        let ann = PrincipalId::new();
        let bob = PrincipalId::new();
        let dev = PrincipalId::new();
        let s1 = reg.attach(SessionId::new(), dev, Some(ann), "headset-1", Some(ctx_a), tx1);
        let s2 = reg.attach(SessionId::new(), bob, Some(bob), "headset-2", Some(ctx_b), tx2);
        assert_eq!(reg.count(), 2);
        // Ann reaches her enrolled device headset, never Bob's newer headset.
        assert_eq!(
            reg.authorized_sender(Some(ctx_a), ann, Some(ann), false)
                .unwrap()
                .0
                .attach_id,
            s1.attach_id
        );
        // A stranger without matching principal/owner/context gets no headset.
        assert!(
            reg.authorized_sender(Some(ContextId::new()), PrincipalId::new(), None, false)
                .is_none()
        );
        // Bob reaches his own headset.
        assert_eq!(
            reg.authorized_sender(None, bob, Some(bob), false)
                .unwrap()
                .0
                .attach_id,
            s2.attach_id
        );
        assert!(reg.detach(s1.attach_id));
        assert!(!reg.detach(s1.attach_id));
        assert_eq!(reg.count(), 1);
    }
}
