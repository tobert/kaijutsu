//! Audio-node registry: the daemons the kernel's `kj audio` verbs reach.
//!
//! An audio daemon attaches through `attachAudioNode`, which the server admits
//! only when the connection's authenticated principal is the character named
//! exactly the node (`audio/<host>`). The registry holds one request channel
//! per daemon process, keyed by its `instance` token. Only kernel code takes a
//! sender from it, and only for the closed action set [`AUDIO_ACTIONS`]; no
//! client has a path that forwards a request.
//!
//! Every attach mints an attach token. The attaching connection detaches by
//! that token when it drops, so a stale connection's teardown never removes a
//! newer attach, and the same principal re-attaching an instance replaces its
//! own entry.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use kaijutsu_types::PrincipalId;
use tokio::sync::{mpsc, oneshot};

/// The actions the kernel may send an audio daemon. Anything else is refused
/// before it leaves the kernel.
pub const AUDIO_ACTIONS: &[&str] = &[
    "inventory",
    "midi_window",
    "keep",
    "keep_status",
    "keep_read",
    "keep_retry",
    "keep_cancel",
    "keep_release",
    // No daemon implements these; `builtin.perform` and `rehearsal` are compiled for tests only.
    #[cfg(test)]
    "perform_note",
    #[cfg(test)]
    "perform_end",
    #[cfg(test)]
    "perform_bar",
    #[cfg(test)]
    "perform_stop",
];

/// A request to an audio daemon, dispatched over a bridge channel.
#[derive(Debug)]
pub struct AudioRequest {
    pub action: String,
    /// JSON-encoded parameters.
    pub params: Vec<u8>,
    /// Daemon reply: JSON except for the raw Data returned by `keep_read`.
    pub reply: oneshot::Sender<Result<Vec<u8>, String>>,
}

/// The `audio/<host>` shape: a non-empty host of one path segment, so not
/// `.`, `..`, or anything with whitespace or control characters. The name
/// becomes a directory under `/run/audio`.
pub fn is_audio_node_name(node: &str) -> bool {
    node.strip_prefix("audio/").is_some_and(|host| {
        !host.is_empty()
            && !host.contains('/')
            && host != "."
            && host != ".."
            && !host.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

/// An attached audio daemon.
#[derive(Debug, Clone)]
pub struct AudioNodeInfo {
    pub node: String,
    pub instance: String,
    pub principal: PrincipalId,
    pub attached_at: u64,
    /// Unique per attach; see the module docs.
    pub attach_id: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioNodeError {
    #[error("'{0}' is not an audio node name; expected audio/<host>")]
    BadNode(String),
    #[error("an audio node needs a non-empty instance token")]
    NoInstance,
    #[error("audio instance '{instance}' is held by another principal or node")]
    InstanceHeld { instance: String },
}

#[derive(Default)]
pub struct AudioNodeRegistry {
    nodes: HashMap<String, (AudioNodeInfo, mpsc::Sender<AudioRequest>)>,
    next_attach: u64,
}

impl AudioNodeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach `instance` of `node`, replacing the same principal's previous
    /// entry for that instance. The caller has already checked that
    /// `principal` is the character named `node`.
    pub fn attach(
        &mut self,
        node: &str,
        instance: &str,
        principal: PrincipalId,
        sender: mpsc::Sender<AudioRequest>,
    ) -> Result<AudioNodeInfo, AudioNodeError> {
        if !is_audio_node_name(node) {
            return Err(AudioNodeError::BadNode(node.to_string()));
        }
        if instance.is_empty() {
            return Err(AudioNodeError::NoInstance);
        }
        if let Some((held, _)) = self.nodes.get(instance)
            && (held.principal != principal || held.node != node)
        {
            return Err(AudioNodeError::InstanceHeld { instance: instance.to_string() });
        }
        self.next_attach += 1;
        let info = AudioNodeInfo {
            node: node.to_string(),
            instance: instance.to_string(),
            principal,
            attached_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            attach_id: self.next_attach,
        };
        self.nodes.insert(instance.to_string(), (info.clone(), sender));
        Ok(info)
    }

    /// After `info` attached: drop every other instance of the same node held
    /// by the same principal. A restarted daemon mints a new instance token
    /// while the old connection may still be half open; the newest attach is
    /// the node, so `kj audio` sees exactly one. Returns what was dropped.
    pub fn displace_siblings(&mut self, info: &AudioNodeInfo) -> Vec<AudioNodeInfo> {
        let stale: Vec<String> = self
            .nodes
            .iter()
            .filter(|(instance, (held, _))| {
                **instance != info.instance && held.node == info.node && held.principal == info.principal
            })
            .map(|(instance, _)| instance.clone())
            .collect();
        stale.iter().filter_map(|i| self.nodes.remove(i)).map(|(held, _)| held).collect()
    }

    /// Detach `instance` only if it still carries `attach_id`.
    pub fn detach_attachment(&mut self, instance: &str, attach_id: u64) -> bool {
        let is_mine = self
            .nodes
            .get(instance)
            .is_some_and(|(info, _)| info.attach_id == attach_id);
        if is_mine {
            self.nodes.remove(instance);
        }
        is_mine
    }

    pub(crate) fn attachment_for(
        &self, node: &str, instance: &str,
    ) -> Option<(&AudioNodeInfo, &mpsc::Sender<AudioRequest>)> {
        self.nodes.get(instance).filter(|(info, _)| info.node == node).map(|(info, sender)| (info, sender))
    }

    /// The request channel and owner of `instance`, only when it is an
    /// instance of `node`: a token reused under another node never answers.
    pub fn sender_for(
        &self,
        node: &str,
        instance: &str,
    ) -> Option<(mpsc::Sender<AudioRequest>, PrincipalId)> {
        self.attachment_for(node, instance).map(|(info, sender)| (sender.clone(), info.principal))
    }

    /// Every attached instance of `node`.
    /// Every node with a connected instance, each once, sorted.
    pub fn node_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.nodes.values().map(|(info, _)| info.node.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    pub fn instances_of(&self, node: &str) -> Vec<AudioNodeInfo> {
        self.nodes
            .values()
            .filter(|(info, _)| info.node == node)
            .map(|(info, _)| info.clone())
            .collect()
    }

    pub fn count(&self) -> usize {
        self.nodes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> mpsc::Sender<AudioRequest> {
        mpsc::channel(4).0
    }

    #[test]
    fn node_names_have_one_host_segment() {
        assert!(is_audio_node_name("audio/ember"));
        for bad in [
            "audio/", "audio", "audio/a/b", "ember", "audio//", "Audio/ember", "xaudio/ember",
            "audio/..", "audio/.", "audio/a b", "audio/ ", "audio/a\tb", "audio/a\nb", "audio/\u{a0}",
        ] {
            assert!(!is_audio_node_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_reattach_replaces_and_the_stale_teardown_is_a_no_op() {
        let mut reg = AudioNodeRegistry::new();
        let p = PrincipalId::new();
        let old = reg.attach("audio/ember", "i1", p, channel()).unwrap();
        let new = reg.attach("audio/ember", "i1", p, channel()).unwrap();
        assert_ne!(old.attach_id, new.attach_id);
        assert_eq!(reg.count(), 1);
        assert!(!reg.detach_attachment("i1", old.attach_id), "stale teardown must not detach the newer attach");
        assert!(reg.sender_for("audio/ember", "i1").is_some());
        assert!(reg.detach_attachment("i1", new.attach_id));
        assert!(reg.sender_for("audio/ember", "i1").is_none());
    }

    #[test]
    fn an_instance_belongs_to_its_principal_and_node() {
        let mut reg = AudioNodeRegistry::new();
        let p = PrincipalId::new();
        reg.attach("audio/ember", "i1", p, channel()).unwrap();
        assert!(matches!(
            reg.attach("audio/ember", "i1", PrincipalId::new(), channel()),
            Err(AudioNodeError::InstanceHeld { .. })
        ));
        assert!(matches!(
            reg.attach("audio/harbor", "i1", p, channel()),
            Err(AudioNodeError::InstanceHeld { .. })
        ));
        assert!(matches!(reg.attach("audio/ember", "", p, channel()), Err(AudioNodeError::NoInstance)));
        assert!(matches!(reg.attach("ember", "i2", p, channel()), Err(AudioNodeError::BadNode(_))));
    }

    #[test]
    fn a_new_instance_of_a_node_displaces_the_old_one() {
        let mut reg = AudioNodeRegistry::new();
        let p = PrincipalId::new();
        reg.attach("audio/ember", "old", p, channel()).unwrap();
        reg.attach("audio/harbor", "same-principal-other-node", p, channel()).unwrap();
        reg.attach("audio/ember", "other-principal-same-node", PrincipalId::new(), channel()).unwrap();
        let new = reg.attach("audio/ember", "new", p, channel()).unwrap();
        let displaced = reg.displace_siblings(&new);
        assert_eq!(displaced.iter().map(|i| i.instance.as_str()).collect::<Vec<_>>(), ["old"]);
        let mut ember: Vec<_> = reg.instances_of("audio/ember").into_iter().map(|i| i.instance).collect();
        ember.sort();
        assert_eq!(ember, ["new", "other-principal-same-node"], "another principal's instance is untouched");
        assert_eq!(reg.instances_of("audio/harbor").len(), 1, "the same principal's other node is untouched");
    }

    #[test]
    fn a_token_answers_only_for_its_own_node() {
        let mut reg = AudioNodeRegistry::new();
        let p = PrincipalId::new();
        reg.attach("audio/ember", "tok", p, channel()).unwrap();
        assert_eq!(reg.sender_for("audio/ember", "tok").unwrap().1, p);
        assert!(reg.sender_for("audio/harbor", "tok").is_none());
    }

    #[test]
    fn instances_of_lists_only_that_node() {
        let mut reg = AudioNodeRegistry::new();
        reg.attach("audio/ember", "a", PrincipalId::new(), channel()).unwrap();
        reg.attach("audio/harbor", "b", PrincipalId::new(), channel()).unwrap();
        assert_eq!(reg.instances_of("audio/ember").len(), 1);
        assert!(reg.instances_of("audio/nobody").is_empty());
    }
}
