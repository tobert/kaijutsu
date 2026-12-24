//! One-shot performance consent. Presence and profile names are never authority.
//! The first milestone has no live issuer or device transport.

use crate::audio_nodes::{AudioNodeInfo, AudioNodeRegistry, AudioRequest};
use crate::invocation::Invocation;
use kaijutsu_audio::performance::{EndpointPin, LeaseId, NoteLease, ScopeId, MAX_LEASE_LIFETIME, MAX_NOTE_HOLD, MAX_NOTE_VELOCITY};
use kaijutsu_types::{ContextId, PrincipalId, SessionId};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

// Not serializable, clonable, or inherited by a successor context. Only the
// synthetic fixture issues consent until an operator-controlled path exists.
pub(crate) struct Consent {
    pub(crate) lease: LeaseId,
    owner: (PrincipalId, PrincipalId, ContextId, SessionId),
    pub(crate) provider: AudioNodeInfo,
    /// The channel of the attachment consented to. A later attachment of the
    /// same node is never sent to.
    pub(crate) sender: mpsc::Sender<AudioRequest>,
    /// The ABC voice that plays on `channel`.
    pub(crate) voice: String,
    endpoint: EndpointPin,
    /// One-based.
    pub(crate) channel: u8,
    pub(crate) velocity: u8,
    scope: ScopeId,
    issued: Instant,
    spent: bool,
}

impl Consent {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(lease: LeaseId, inv: &Invocation, node: &AudioNodeInfo, sender: mpsc::Sender<AudioRequest>, endpoint: EndpointPin,
            voice: &str, channel: u8, velocity: u8, scope: ScopeId, issued: Instant) -> Option<Self> {
        if endpoint.device != "jd-xi" || endpoint.address.trim().is_empty() || endpoint.generation == 0
            || !matches!(channel, 1 | 2 | 3 | 10) || scope.0 == 0
            || !(1..=MAX_NOTE_VELOCITY).contains(&velocity) {
            return None;
        }
        Some(Self {
            lease, sender, voice: voice.into(),
            owner: (inv.principal_id, inv.actor_id, inv.context_id?, inv.session_id),
            provider: node.clone(), endpoint, channel, velocity, scope, issued, spent: false,
        })
    }

    /// Unspent, and issued to exactly this caller, context and session.
    pub(crate) fn held_by(&self, inv: &Invocation) -> bool {
        !self.spent && inv.context_id.is_some_and(|ctx| self.owner == (inv.principal_id, inv.actor_id, ctx, inv.session_id))
    }

    pub(crate) fn take(&mut self, inv: &Invocation, nodes: &AudioNodeRegistry, channel: u8, pitch: u8, velocity: u8,
            hold: Duration, now: Instant) -> Result<NoteLease, &'static str> {
        if !self.held_by(inv) {
            return Err("no matching session consent");
        }
        let expires = self.issued + MAX_LEASE_LIFETIME;
        if now < self.issued || now >= expires || hold.is_zero() || hold > MAX_NOTE_HOLD || hold > expires - now
            || channel != self.channel || pitch > 127 || !(1..=96).contains(&velocity) {
            return Err("note outside consent");
        }
        let attached = nodes.instances_of(&self.provider.node);
        let [node] = attached.as_slice() else { return Err("missing or ambiguous provider") };
        if node.instance != self.provider.instance || node.principal != self.provider.principal
            || node.attach_id != self.provider.attach_id
            || !nodes.sender_for(&node.node, &node.instance).is_some_and(|(tx, _)| !tx.is_closed() && tx.same_channel(&self.sender)) {
            return Err("provider changed or disconnected");
        }
        self.spent = true;
        Ok(NoteLease::new(self.lease, self.scope, self.endpoint.clone(), channel - 1, pitch, velocity, now, expires, hold))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_audio::performance::{EndpointRoute, NoteGuard};

    #[test]
    fn one_consent_one_attachment_one_note() {
        let now = Instant::now();
        let mut registry = AudioNodeRegistry::new();
        let (tx, _rx) = mpsc::channel(1);
        let provider = PrincipalId::new();
        let node = registry.attach("audio/test", "one", provider, tx.clone()).unwrap();
        let caller = Invocation::new(PrincipalId::new(), Some(ContextId::new()), SessionId::new());
        let route = EndpointRoute { device: "jd-xi".into(), address: "test:1".into(), generation: 7 };
        let approve = || Consent::new(LeaseId(1), &caller, &node, tx.clone(), route.pin(), "lead", 10, 80, ScopeId(1), now).unwrap();
        let note = |consent: &mut Consent, who: &Invocation, registry: &AudioNodeRegistry, at| {
            consent.take(who, registry, 10, 60, 96, Duration::from_millis(100), at)
        };
        let elsewhere = mpsc::channel(1).0;
        let mut misdirected = Consent::new(LeaseId(1), &caller, &node, elsewhere, route.pin(), "lead", 10, 80, ScopeId(1), now).unwrap();
        assert!(note(&mut misdirected, &caller, &registry, now).is_err(), "the sender must be the attachment's own");
        let mut consent = approve();
        let mut other = caller.clone();
        other.session_id = SessionId::new();
        assert!(note(&mut consent, &other, &registry, now).is_err());
        other = caller.clone();
        other.actor_id = PrincipalId::new();
        assert!(note(&mut consent, &other, &registry, now).is_err());
        other = caller.clone();
        other.context_id = Some(ContextId::new());
        assert!(note(&mut consent, &other, &registry, now).is_err());
        for (ch, velocity, ms) in [(1, 96, 100), (10, 97, 100), (10, 95, 2001), (10, 0, 100)] {
            assert!(consent.take(&caller, &registry, ch, 60, velocity, Duration::from_millis(ms), now).is_err());
        }
        let lease = note(&mut consent, &caller, &registry, now).unwrap();
        assert_eq!(lease.channel, 9);
        assert!(note(&mut consent, &caller, &registry, now).is_err());
        let mut sink = NoteGuard::new(ScopeId(1));
        sink.start(lease, &[route.clone()], now).unwrap();
        assert!(sink.advance(now + Duration::from_millis(100)).is_some());
        assert!(note(&mut approve(), &caller, &registry, now + MAX_LEASE_LIFETIME).is_err());
        let duplicate = registry.attach("audio/test", "two", provider, tx.clone()).unwrap();
        assert!(note(&mut approve(), &caller, &registry, now).is_err());
        registry.detach_attachment("two", duplicate.attach_id);
        registry.attach("audio/test", "one", provider, tx.clone()).unwrap();
        assert!(note(&mut approve(), &caller, &registry, now).is_err());
    }
}
