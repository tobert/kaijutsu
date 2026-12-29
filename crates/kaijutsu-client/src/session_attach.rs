//! Bind an agent session to its context through `kj session attach`.
//!
//! The kernel owns the binding (`docs/contexts.md`, "Agent sessions"): it
//! finds or creates the session's context, replaces a dead one, and picks
//! the label. A client says which session it is and runs the verb from the
//! context the new one answers to, a root console for a top-level session
//! ([`crate::choose_parent`]).

use kaijutsu_types::{ContextId, SourcePos};

use crate::actor::{ActorHandle, CallError};

/// One `kj session attach`: a top-level session, or one of its subagents.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionAttach<'a> {
    /// The agent host, such as `claude-code`, `acp`, or `kjc`.
    pub agent: &'a str,
    /// The agent's id for the session.
    pub session: &'a str,
    /// An explicit label for a new context.
    pub label: Option<&'a str>,
    /// A subagent's id and type. A subagent inherits cwd and host from its
    /// session, so a subagent attach carries neither.
    pub subagent: Option<(&'a str, Option<&'a str>)>,
    /// The character that performs a new context.
    pub character: Option<&'a str>,
    /// The working directory for a new context.
    pub cwd: Option<&'a str>,
    /// The hostname recorded as a new context's origin.
    pub host: Option<&'a str>,
}

impl SessionAttach<'_> {
    /// The `kj` argv for this attach.
    pub fn argv(&self) -> Vec<String> {
        let mut argv: Vec<String> = ["session", "attach", "--agent", self.agent, "--session", self.session]
            .into_iter()
            .map(String::from)
            .collect();
        let mut flag = |name: &str, value: &str| {
            argv.push(name.to_string());
            argv.push(value.to_string());
        };
        match self.subagent {
            Some((id, kind)) => {
                flag("--subagent", id);
                if let Some(kind) = kind.filter(|kind| !kind.is_empty()) {
                    flag("--type", kind);
                }
            }
            None => {
                if let Some(label) = self.label.filter(|label| !label.is_empty()) {
                    flag("--label", label);
                }
                if let Some(cwd) = self.cwd {
                    flag("--cwd", cwd);
                }
                if let Some(host) = self.host.filter(|host| !host.is_empty()) {
                    flag("--host", host);
                }
            }
        }
        if let Some(character) = self.character {
            flag("--character", character);
        }
        argv
    }
}

/// Where a context's mirror of a session log stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirrored {
    /// The kernel keeps no log positions: it would take a position written
    /// twice as two blocks.
    Unsupported,
    /// The newest position the context holds, if it holds any.
    UpTo(Option<SourcePos>),
}

/// The context a session is bound to, from the attach reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedSession {
    pub context_id: ContextId,
    /// The kernel's label for the context.
    pub label: String,
    /// True when the kernel made a context: a first attach, or the
    /// replacement of a dead one.
    pub created: bool,
    /// The dead context a new one replaced.
    pub previous: Option<ContextId>,
    /// The kernel's refusal of `cwd` for a new context, which it then made
    /// without one.
    pub cwd_refused: Option<String>,
    /// What the kernel holds of the session's log.
    pub mirrored: Mirrored,
}

impl AttachedSession {
    /// Read the attach verb's `.data`.
    pub fn from_data(data: &serde_json::Value) -> Result<Self, String> {
        let id = data
            .get("context_id")
            .and_then(serde_json::Value::as_str)
            .ok_or("kj session attach returned no context_id")?;
        let context_id = ContextId::parse(id).map_err(|e| format!("kj session attach returned an invalid context_id '{id}': {e}"))?;
        let previous = match data.get("previous_context").and_then(serde_json::Value::as_str) {
            Some(id) => Some(
                ContextId::parse(id)
                    .map_err(|e| format!("kj session attach returned an invalid previous_context '{id}': {e}"))?,
            ),
            None => None,
        };
        // A kernel that keeps positions always sends the key, null for none.
        let mirrored = match data.get("mirrored") {
            None => Mirrored::Unsupported,
            Some(serde_json::Value::Null) => Mirrored::UpTo(None),
            Some(at) => {
                let step = at.get("step").and_then(serde_json::Value::as_u64);
                let part = at.get("part").and_then(serde_json::Value::as_u64).and_then(|p| u32::try_from(p).ok());
                match (step, part) {
                    (Some(step), Some(part)) => Mirrored::UpTo(Some(SourcePos { step, part })),
                    _ => return Err(format!("kj session attach returned an invalid mirrored position: {at}")),
                }
            }
        };
        Ok(Self {
            mirrored,
            context_id,
            label: data.get("label").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
            created: data.get("created").and_then(serde_json::Value::as_bool).unwrap_or(false),
            previous,
            cwd_refused: data.get("cwd_refused").and_then(serde_json::Value::as_str).map(str::to_owned),
        })
    }
}

/// Why [`ActorHandle::attach_session`] failed.
#[derive(Debug)]
pub enum AttachError {
    /// The call never produced a `kj` result: connection, timeout, shutdown.
    Call(CallError),
    /// A gate holds the attach for its reviewer; the refusal names the ask.
    /// Once allowed it runs as given, and the next attach finds the context.
    Held { refusal: kaijutsu_types::Refusal },
    /// The kernel ran the verb and refused, with its message.
    Refused(String),
}

impl AttachError {
    /// The ask a held attach waits on.
    pub fn ask_id(&self) -> Option<&str> {
        match self {
            Self::Held { refusal } => refusal.ask_id(),
            _ => None,
        }
    }
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Call(e) => write!(f, "kj session attach failed: {e}"),
            Self::Held { refusal } => write!(f, "kj session attach is held for approval ({refusal})"),
            Self::Refused(message) => write!(f, "kj session attach refused: {message}"),
        }
    }
}

impl std::error::Error for AttachError {}

impl ActorHandle {
    /// Run `kj session attach` from `from`, authoring no blocks there, and
    /// return the bound context. The caller joins it.
    pub async fn attach_session(&self, from: ContextId, attach: &SessionAttach<'_>) -> Result<AttachedSession, AttachError> {
        let result = match self.execute_kj_quiet(from, attach.argv()).await {
            Ok(result) => result,
            Err(CallError::Refused(refusal)) if refusal.ask_id().is_some() => return Err(AttachError::Held { refusal }),
            Err(e) => return Err(AttachError::Call(e)),
        };
        if result.exit_code != 0 {
            let detail = if result.stderr.trim().is_empty() { &result.stdout } else { &result.stderr };
            return Err(AttachError::Refused(detail.trim().to_string()));
        }
        let data = result.data.ok_or_else(|| AttachError::Refused("the verb succeeded without data".into()))?;
        AttachedSession::from_data(&data).map_err(AttachError::Refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_top_level_attach_carries_cwd_host_and_character() {
        let attach = SessionAttach {
            agent: "claude-code",
            session: "s1",
            character: Some("claude"),
            cwd: Some("/work/proj"),
            host: Some("ember"),
            ..Default::default()
        };
        assert_eq!(
            attach.argv(),
            ["session", "attach", "--agent", "claude-code", "--session", "s1", "--cwd", "/work/proj", "--host", "ember", "--character", "claude"]
        );
    }

    #[test]
    fn a_subagent_attach_carries_its_type_and_not_the_sessions_cwd() {
        let attach = SessionAttach {
            agent: "claude-code",
            session: "s1",
            subagent: Some(("a1", Some("Explore"))),
            cwd: Some("/work/proj"),
            host: Some("ember"),
            ..Default::default()
        };
        assert_eq!(attach.argv(), ["session", "attach", "--agent", "claude-code", "--session", "s1", "--subagent", "a1", "--type", "Explore"]);
        let bare = SessionAttach { agent: "kjc", session: "kjc", ..Default::default() };
        assert_eq!(bare.argv(), ["session", "attach", "--agent", "kjc", "--session", "kjc"]);
    }

    #[test]
    fn a_top_level_attach_emits_label_only_when_non_empty_and_not_a_subagent() {
        let labeled = SessionAttach {
            agent: "agy-acp",
            session: "s1",
            label: Some("worker-1"),
            ..Default::default()
        };
        assert_eq!(labeled.argv(), ["session", "attach", "--agent", "agy-acp", "--session", "s1", "--label", "worker-1"]);

        let empty = SessionAttach {
            agent: "agy-acp",
            session: "s1",
            label: Some(""),
            ..Default::default()
        };
        assert_eq!(empty.argv(), ["session", "attach", "--agent", "agy-acp", "--session", "s1"]);

        let unlabeled = SessionAttach {
            agent: "agy-acp",
            session: "s1",
            label: None,
            ..Default::default()
        };
        assert_eq!(unlabeled.argv(), ["session", "attach", "--agent", "agy-acp", "--session", "s1"]);

        let subagent = SessionAttach {
            agent: "agy-acp",
            session: "s1",
            label: Some("worker-1"),
            subagent: Some(("a1", None)),
            ..Default::default()
        };
        assert_eq!(subagent.argv(), ["session", "attach", "--agent", "agy-acp", "--session", "s1", "--subagent", "a1"]);
    }

    #[test]
    fn the_reply_reads_the_context_and_what_replaced_it() {
        let old = ContextId::new();
        let new = ContextId::new();
        let reply = serde_json::json!({
            "context_id": new.to_hex(), "label": "kjc", "created": true,
            "previous_context": old.to_hex(), "cwd_refused": null,
        });
        let attached = AttachedSession::from_data(&reply).unwrap();
        assert_eq!(attached, AttachedSession { context_id: new, label: "kjc".into(), created: true, previous: Some(old), cwd_refused: None, mirrored: Mirrored::Unsupported });
        let mut empty = reply.clone();
        empty["mirrored"] = serde_json::Value::Null;
        assert_eq!(AttachedSession::from_data(&empty).unwrap().mirrored, Mirrored::UpTo(None));
        let mut reply = reply;
        reply["mirrored"] = serde_json::json!({"step": 7, "part": 2});
        assert_eq!(AttachedSession::from_data(&reply).unwrap().mirrored, Mirrored::UpTo(Some(SourcePos { step: 7, part: 2 })));
        reply["mirrored"] = serde_json::json!({"step": 7});
        assert!(AttachedSession::from_data(&reply).is_err(), "half a position is not a position");
        assert!(AttachedSession::from_data(&serde_json::json!({"label": "x"})).is_err());
    }
}
