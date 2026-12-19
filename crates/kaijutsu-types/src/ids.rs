//! Typed identifiers for principals, kernels, contexts, and sessions.
//!
//! All ID types wrap UUIDv7 (time-ordered, globally unique). They're opaque on
//! the wire (16 bytes / `Data` in Cap'n Proto) and display as standard UUID text
//! for logging. The `short()` form is the *last* 8 hex chars — the random tail.
//! UUIDv7 front-loads a millisecond clock, so any leading slice collides for
//! every ID minted in the same ~65s window; the entropy lives in the tail. Both
//! human display and prefix resolution read from that tail (see `matches_short`).
//!
//! `PrincipalId` also has a deterministic sentinel via `PrincipalId::system()`,
//! derived from UUIDv5 for kernel-generated blocks.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A principal identifier (UUIDv7, or UUIDv5 for sentinels).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrincipalId(uuid::Uuid);

/// A kernel identifier (UUIDv7).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KernelId(uuid::Uuid);

/// A context identifier (UUIDv7).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextId(uuid::Uuid);

/// A session identifier (UUIDv7).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(uuid::Uuid);

/// One admitted model turn (UUIDv7), including startup and queued work.
/// Opaque identity, not an admission sequence or ordering guarantee.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(uuid::Uuid);

/// A workspace identifier (UUIDv7).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceId(uuid::Uuid);

/// A preset identifier (UUIDv7).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PresetId(uuid::Uuid);

/// An LLM backend identifier (UUIDv7). A *backend* is one configured endpoint
/// — a free-form unique `name` plus a closed `kind` (anthropic/deepseek/
/// openai). The name/kind split is the thing the old TOML conflated.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BackendId(uuid::Uuid);

/// A cast identifier (UUIDv7). A *cast* is a named ensemble: role → backend +
/// model + tunables, one slot per role.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CastId(uuid::Uuid);

/// A board identifier (UUIDv7). A *board* is a shared container of topics
/// owned by a character or a context (`docs/board.md`).
#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BoardId(uuid::Uuid);

// ── Shared behavior ─────────────────────────────────────────────────────────

macro_rules! impl_typed_id {
    ($T:ident, $name:literal) => {
        impl $T {
            /// Create a new time-ordered ID (UUIDv7).
            pub fn new() -> Self {
                Self(uuid::Uuid::now_v7())
            }

            /// The 8 high-entropy hex chars from the random tail of the
            /// UUIDv7 — for human display and prefix resolution. NOT the front:
            /// UUIDv7's leading bits are a millisecond timestamp shared by every
            /// ID minted in the same ~65s window, so a leading slice is the worst
            /// possible choice for a distinguishing handle.
            pub fn short(&self) -> String {
                let hex = self.0.as_simple().to_string();
                hex[hex.len() - 8..].to_string()
            }

            /// Full 32-character hex string (no hyphens).
            pub fn to_hex(&self) -> String {
                self.0.as_simple().to_string()
            }

            /// The raw 16 bytes.
            pub fn as_bytes(&self) -> &[u8; 16] {
                self.0.as_bytes()
            }

            /// Reconstruct from 16 bytes.
            pub fn from_bytes(b: [u8; 16]) -> Self {
                Self(uuid::Uuid::from_bytes(b))
            }

            /// Try to reconstruct from a byte slice (must be exactly 16 bytes).
            pub fn try_from_slice(b: &[u8]) -> Option<Self> {
                if b.len() == 16 {
                    let mut arr = [0u8; 16];
                    arr.copy_from_slice(b);
                    Some(Self::from_bytes(arr))
                } else {
                    None
                }
            }

            /// Parse from a hex string (32 chars, no hyphens) or standard UUID format.
            pub fn parse(s: &str) -> Result<Self, uuid::Error> {
                uuid::Uuid::parse_str(s).map(Self)
            }

            /// Prefer a label for display; fall back to short hex.
            pub fn display_or(&self, label: Option<&str>) -> String {
                match label {
                    Some(l) if !l.is_empty() => l.to_string(),
                    _ => self.short(),
                }
            }

            /// Does `query` identify this ID? A full id (32-char hex or a
            /// hyphenated UUID) matches exactly; otherwise `query` is treated as
            /// a prefix of the entropy-rich `short()` form — the thing you see is
            /// the thing you type. Never matches a leading slice of the raw hex:
            /// that front is a shared millisecond timestamp in UUIDv7.
            pub fn matches_short(&self, query: &str) -> bool {
                if let Ok(full) = Self::parse(query) {
                    return *self == full;
                }
                self.short().starts_with(query)
            }

            /// A nil / zero ID — for sentinel values only.
            pub fn nil() -> Self {
                Self(uuid::Uuid::nil())
            }

            /// Check if this is the nil ID.
            pub fn is_nil(&self) -> bool {
                self.0.is_nil()
            }
        }

        impl Default for $T {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<uuid::Uuid> for $T {
            fn from(u: uuid::Uuid) -> Self {
                Self(u)
            }
        }

        impl From<$T> for uuid::Uuid {
            fn from(id: $T) -> uuid::Uuid {
                id.0
            }
        }

        impl From<[u8; 16]> for $T {
            fn from(b: [u8; 16]) -> Self {
                Self::from_bytes(b)
            }
        }

        impl From<$T> for [u8; 16] {
            fn from(id: $T) -> [u8; 16] {
                *id.as_bytes()
            }
        }

        impl fmt::Display for $T {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                // Full UUID with hyphens for log readability
                write!(f, "{}", self.0)
            }
        }

        impl fmt::Debug for $T {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", $name, self.short())
            }
        }

        impl PrefixResolvable for $T {
            fn matches_short(&self, query: &str) -> bool {
                self.matches_short(query)
            }
            fn short(&self) -> String {
                self.short()
            }
        }
    };
}

impl_typed_id!(PrincipalId, "PrincipalId");
impl_typed_id!(KernelId, "KernelId");
impl_typed_id!(ContextId, "ContextId");
impl_typed_id!(SessionId, "SessionId");
impl_typed_id!(TurnId, "TurnId");
impl_typed_id!(WorkspaceId, "WorkspaceId");
impl_typed_id!(PresetId, "PresetId");
impl_typed_id!(BackendId, "BackendId");
impl_typed_id!(CastId, "CastId");
impl_typed_id!(BoardId, "BoardId");

// ── PrefixResolvable ────────────────────────────────────────────────────────

/// Trait for typed IDs that support prefix-based resolution.
///
/// Implemented automatically by `impl_typed_id!`. Enables generic
/// `resolve_prefix()` for any ID type, not just `ContextId`.
pub trait PrefixResolvable: Copy + PartialEq {
    /// Does `query` identify this ID? A full id matches exactly; otherwise a
    /// prefix of the entropy-rich `short()` form. See `matches_short`.
    fn matches_short(&self, query: &str) -> bool;
    /// The entropy-tail short form — for display and ambiguity reporting.
    fn short(&self) -> String;
}

// ── PrincipalId sentinels ───────────────────────────────────────────────────

/// Fixed namespace for deriving deterministic PrincipalIds via UUIDv5.
const KAIJUTSU_PRINCIPAL_NS: uuid::Uuid = uuid::uuid!("e8a3c6f1-7b2d-4e90-a5f8-1c9d0e3b4a67");

impl PrincipalId {
    /// The well-known "system" principal.
    ///
    /// Used for kernel-generated blocks (shell output, system messages, etc.).
    /// Deterministic: same value every time (UUIDv5 derived from `b"system"`).
    pub fn system() -> Self {
        Self(uuid::Uuid::new_v5(&KAIJUTSU_PRINCIPAL_NS, b"system"))
    }

    /// The well-known "beat" principal — author of transport-*played* cells.
    ///
    /// A cell is played by `beat()` when the **transport itself** produced it:
    /// `UseLastGood` fallback repeats and `Literal` fills. A player-derived cell
    /// (resolved from the ABC a model/human turn produced) is authored by that
    /// player, not by `beat()` — attributing vamp-insurance to the player would be
    /// false provenance, and attributing a real performance to `beat()` would
    /// erase the player. So `beat()` is the transport's own author lane, not "the
    /// author of every materialized cell."
    ///
    /// Giving the transport its own deterministic author lane keeps its
    /// `(principal, seq)` row-id space disjoint from turn blocks and `system()`
    /// output. Note: a track is the lane, `principal_id` is who played — one
    /// track's blocks span both the player's lane and `beat()`'s. Deterministic
    /// (UUIDv5 from `b"hyoushigi"`).
    pub fn beat() -> Self {
        Self(uuid::Uuid::new_v5(&KAIJUTSU_PRINCIPAL_NS, b"hyoushigi"))
    }

    /// The principal for an **agent session** — a Claude Code session, or any
    /// other long-lived agent identity that outlives the process hosting it.
    ///
    /// Deterministic (UUIDv5 over `session_key`), and that is the whole point:
    /// an agent's identity must survive the process. The MCP used to mint
    /// `PrincipalId::new()` once per launch, so a single Claude Code session
    /// authored under a *different* principal after every `/mcp reconnect`,
    /// and one context accumulated blocks from N anonymous principals with no
    /// way to tell they were the same agent. Local mode dodged the question
    /// entirely by stamping `system()`, which erases the agent instead.
    ///
    /// Deriving from the session key makes "who wrote this?" answerable and
    /// stable, the same property `b356fc45` established for drift and rc
    /// blocks. Same key in ⇒ same principal out, on any process, on any host.
    ///
    /// `session_key` must be the *stable* session identity, not a placeholder.
    /// For Claude Code that is the session id carried on hook events — **not**
    /// startup transcript detection, which can report a previous session's id
    /// (see `hook_listener`'s capture rule, where `session.start` is
    /// authoritative and overwrites).
    pub fn for_agent_session(session_key: &str) -> Self {
        Self(uuid::Uuid::new_v5(
            &KAIJUTSU_PRINCIPAL_NS,
            session_key.as_bytes(),
        ))
    }

    /// Whether this id has the shape [`Self::for_agent_session`] gives: a v5
    /// id that is not one of the kernel's own well-known principals. The
    /// shape is all that can be known, because the derivation does not
    /// invert. A person or a character is never this shape: those ids are
    /// minted by `new()`, a v7. A server uses it to tell a mirrored session
    /// identity from a principal that speaks for someone.
    pub fn is_agent_session_shaped(&self) -> bool {
        self.0.get_version_num() == 5 && *self != Self::system() && *self != Self::beat()
    }
}

// ── Prefix resolution ───────────────────────────────────────────────────────

/// Error from ambiguous prefix resolution.
#[derive(Debug, thiserror::Error)]
pub enum PrefixError {
    #[error("no match for prefix '{0}'")]
    NoMatch(String),
    #[error("ambiguous prefix '{prefix}': matches {candidates:?}")]
    Ambiguous {
        prefix: String,
        candidates: Vec<String>,
    },
}

/// Resolve a query string against a set of typed IDs with optional labels.
///
/// Works with any `PrefixResolvable` type — `ContextId`, `KernelId`, etc.
///
/// Resolution order:
/// 1. Exact label match
/// 2. Unique label prefix match
/// 3. Unique short-id match (full id, or a prefix of the entropy-tail `short()`)
/// 4. Error (no match or ambiguous)
pub fn resolve_prefix<'a, T: PrefixResolvable>(
    items: impl Iterator<Item = (T, Option<&'a str>)>,
    query: &str,
) -> Result<T, PrefixError> {
    let entries: Vec<(T, Option<&str>)> = items.collect();

    // 1. Exact label match (must be unique — ambiguous if multiple)
    let exact: Vec<_> = entries
        .iter()
        .filter_map(|&(id, label)| label.filter(|l| *l == query).map(|l| (id, l)))
        .collect();
    match exact.len() {
        1 => return Ok(exact[0].0),
        n if n > 1 => {
            return Err(PrefixError::Ambiguous {
                prefix: query.to_string(),
                candidates: exact.iter().map(|(_, l)| l.to_string()).collect(),
            });
        }
        _ => {}
    }

    // 2. Unique label prefix match
    let label_matches: Vec<(T, &str)> = entries
        .iter()
        .filter_map(|&(id, label)| {
            label.and_then(|l| {
                if l.starts_with(query) {
                    Some((id, l))
                } else {
                    None
                }
            })
        })
        .collect();

    if label_matches.len() == 1 {
        return Ok(label_matches[0].0);
    }
    if label_matches.len() > 1 {
        return Err(PrefixError::Ambiguous {
            prefix: query.to_string(),
            candidates: label_matches.iter().map(|(_, l)| l.to_string()).collect(),
        });
    }

    // 3. Unique short-id match (full id, or a prefix of the entropy-tail short())
    let hex_matches: Vec<T> = entries
        .iter()
        .filter(|(id, _)| id.matches_short(query))
        .map(|(id, _)| *id)
        .collect();

    match hex_matches.len() {
        0 => Err(PrefixError::NoMatch(query.to_string())),
        1 => Ok(hex_matches[0]),
        _ => Err(PrefixError::Ambiguous {
            prefix: query.to_string(),
            candidates: hex_matches.iter().map(|id| id.short()).collect(),
        }),
    }
}

/// Convenience alias for resolving context IDs by prefix.
pub fn resolve_context_prefix<'a>(
    contexts: impl Iterator<Item = (ContextId, Option<&'a str>)>,
    query: &str,
) -> Result<ContextId, PrefixError> {
    resolve_prefix(contexts, query)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ── Basic ID operations ─────────────────────────────────────────────

    #[test]
    fn test_new_is_unique() {
        let a = ContextId::new();
        let b = ContextId::new();
        assert_ne!(a, b);
    }

    #[test]
    fn test_short_is_8_chars() {
        let id = KernelId::new();
        assert_eq!(id.short().len(), 8);
    }

    #[test]
    fn test_short_is_hex_tail_not_front() {
        let id = ContextId::new();
        let hex = id.to_hex();
        // short() reads the random tail, never the timestamp front.
        assert_eq!(id.short(), hex[hex.len() - 8..]);
        assert_ne!(id.short(), hex[..8]);
    }

    #[test]
    fn test_short_distinct_for_ids_minted_together() {
        // UUIDv7 front-loads a millisecond clock: 1000 IDs minted back-to-back
        // almost certainly share their leading hex. short() must still be unique
        // because it reads the random tail. This test fails loudly if short()
        // ever regresses to a leading slice.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = ContextId::new();
            assert!(
                seen.insert(id.short()),
                "short() collision — likely reading the timestamp front again"
            );
        }
    }

    #[test]
    fn test_matches_short_full_id_exact() {
        let a = ContextId::new();
        let b = ContextId::new();
        assert!(a.matches_short(&a.to_hex())); // 32-char hex
        assert!(a.matches_short(&a.to_string())); // hyphenated UUID
        assert!(!a.matches_short(&b.to_hex()));
    }

    #[test]
    fn test_matches_short_prefix_of_displayed_short() {
        let a = ContextId::new();
        assert!(a.matches_short(&a.short())); // whole short
        assert!(a.matches_short(&a.short()[..4])); // prefix of what you see
        assert!(!a.matches_short("zzzz")); // non-hex garbage
        // A leading slice of the raw hex (the old, broken behavior) must NOT match.
        let front = &a.to_hex()[..8];
        assert!(!a.matches_short(front) || a.short() == *front);
    }

    #[test]
    fn test_hex_is_32_chars() {
        let id = ContextId::new();
        assert_eq!(id.to_hex().len(), 32);
    }

    #[test]
    fn test_roundtrip_bytes() {
        let id = ContextId::new();
        let bytes = *id.as_bytes();
        let id2 = ContextId::from_bytes(bytes);
        assert_eq!(id, id2);
    }

    #[test]
    fn test_try_from_slice() {
        let id = KernelId::new();
        let bytes = id.as_bytes().as_slice();
        assert_eq!(KernelId::try_from_slice(bytes), Some(id));
        assert_eq!(KernelId::try_from_slice(&[0u8; 15]), None);
        assert_eq!(KernelId::try_from_slice(&[0u8; 17]), None);
    }

    #[test]
    fn test_parse_hex() {
        let id = ContextId::new();
        let hex = id.to_hex();
        let parsed = ContextId::parse(&hex).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_parse_uuid_format() {
        let id = ContextId::new();
        let uuid_str = id.to_string(); // has hyphens
        let parsed = ContextId::parse(&uuid_str).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_display_or() {
        let id = ContextId::new();
        assert_eq!(id.display_or(Some("main")), "main");
        assert_eq!(id.display_or(Some("")), id.short());
        assert_eq!(id.display_or(None), id.short());
    }

    #[test]
    fn test_nil() {
        let id = ContextId::nil();
        assert!(id.is_nil());
        assert!(!ContextId::new().is_nil());
    }

    #[test]
    fn test_ordering_is_time_ordered() {
        let ids: Vec<ContextId> = (0..10).map(|_| ContextId::new()).collect();
        for i in 1..ids.len() {
            assert!(ids[i] >= ids[i - 1]);
        }
    }

    // ── Serde roundtrips ────────────────────────────────────────────────

    #[test]
    fn test_serde_roundtrip_context_id() {
        let id = ContextId::new();
        let json = serde_json::to_string(&id).unwrap();
        let parsed: ContextId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_serde_roundtrip_kernel_id() {
        let id = KernelId::new();
        let json = serde_json::to_string(&id).unwrap();
        let parsed: KernelId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_serde_roundtrip_principal_id() {
        let id = PrincipalId::new();
        let json = serde_json::to_string(&id).unwrap();
        let parsed: PrincipalId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_serde_roundtrip_session_id() {
        let id = SessionId::new();
        let json = serde_json::to_string(&id).unwrap();
        let parsed: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, parsed);
    }

    // ── CBOR roundtrips ─────────────────────────────────────────────

    #[test]
    fn test_cbor_roundtrip_context_id() {
        let id = ContextId::new();
        let bytes = crate::codec::encode(&id).unwrap();
        let parsed: ContextId = crate::codec::decode(&bytes).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_cbor_roundtrip_kernel_id() {
        let id = KernelId::new();
        let bytes = crate::codec::encode(&id).unwrap();
        let parsed: KernelId = crate::codec::decode(&bytes).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_cbor_roundtrip_principal_id() {
        let id = PrincipalId::new();
        let bytes = crate::codec::encode(&id).unwrap();
        let parsed: PrincipalId = crate::codec::decode(&bytes).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn test_cbor_roundtrip_session_id() {
        let id = SessionId::new();
        let bytes = crate::codec::encode(&id).unwrap();
        let parsed: SessionId = crate::codec::decode(&bytes).unwrap();
        assert_eq!(id, parsed);
    }

    // ── PrincipalId::system() ───────────────────────────────────────────

    #[test]
    fn test_system_principal_is_deterministic() {
        let a = PrincipalId::system();
        let b = PrincipalId::system();
        assert_eq!(a, b);
    }

    #[test]
    fn test_system_principal_differs_from_new() {
        let system = PrincipalId::system();
        let fresh = PrincipalId::new();
        assert_ne!(system, fresh);
    }

    #[test]
    fn test_system_principal_is_not_nil() {
        assert!(!PrincipalId::system().is_nil());
    }

    // ── PrincipalId::for_agent_session() ────────────────────────────────

    /// The property the whole fix rests on: the same session key yields the
    /// same principal, on any process. This is what lets a Claude Code
    /// session keep one identity across `/mcp reconnect`, instead of the
    /// per-launch `PrincipalId::new()` that scattered one agent's blocks
    /// across N anonymous principals.
    #[test]
    fn agent_session_principal_is_stable_across_processes() {
        let a = PrincipalId::for_agent_session("sess-abc123");
        let b = PrincipalId::for_agent_session("sess-abc123");
        assert_eq!(a, b, "same session key must give the same principal");
    }

    /// The other half: distinct sessions must not collide, or two agents
    /// working in one context would be indistinguishable — the smear this
    /// replaces, in a new outfit.
    #[test]
    fn agent_session_principals_are_distinct_per_session() {
        let a = PrincipalId::for_agent_session("sess-abc123");
        let b = PrincipalId::for_agent_session("sess-def456");
        assert_ne!(a, b);
    }

    /// A session principal is an *agent*, never the kernel's own lanes.
    /// Colliding with `system()` or `beat()` would reintroduce exactly the
    /// false provenance those sentinels are documented to avoid.
    #[test]
    fn agent_session_principal_never_collides_with_kernel_lanes() {
        let agent = PrincipalId::for_agent_session("sess-abc123");
        assert_ne!(agent, PrincipalId::system());
        assert_ne!(agent, PrincipalId::beat());
        assert!(!agent.is_nil());
    }

    /// Guards a subtle way to reintroduce the bug: deriving from a
    /// *placeholder* rather than the stable id. The placeholder label carries
    /// a launch timestamp, so if anyone ever feeds it in here the principal
    /// silently goes back to being per-launch. Distinct keys must stay
    /// distinct — which is exactly why the caller must pass the stable id.
    #[test]
    fn agent_session_principal_follows_the_key_not_the_launch() {
        let stable = PrincipalId::for_agent_session("cc-kaijutsu-sess9");
        let launch_a = PrincipalId::for_agent_session("cc-kaijutsu-0813-1400");
        let launch_b = PrincipalId::for_agent_session("cc-kaijutsu-0813-1502");
        assert_ne!(launch_a, launch_b, "timestamped keys are per-launch — the bug");
        assert_ne!(stable, launch_a);
    }

    // ── Type safety (distinct newtypes) ─────────────────────────────────

    #[test]
    fn test_type_safety_distinct_newtypes() {
        // Same underlying bytes, but different types must not be interchangeable.
        // We can't test compile-time errors, but we verify they don't accidentally
        // share identity through serialization.
        let bytes = *ContextId::new().as_bytes();
        let ctx = ContextId::from_bytes(bytes);
        let kern = KernelId::from_bytes(bytes);
        let princ = PrincipalId::from_bytes(bytes);
        let sess = SessionId::from_bytes(bytes);

        // All have the same underlying bytes...
        assert_eq!(ctx.as_bytes(), kern.as_bytes());
        assert_eq!(kern.as_bytes(), princ.as_bytes());
        assert_eq!(princ.as_bytes(), sess.as_bytes());

        // ...but Debug format shows the type name
        assert!(format!("{:?}", ctx).starts_with("ContextId("));
        assert!(format!("{:?}", kern).starts_with("KernelId("));
        assert!(format!("{:?}", princ).starts_with("PrincipalId("));
        assert!(format!("{:?}", sess).starts_with("SessionId("));
    }

    // ── Display / Debug formatting ──────────────────────────────────────

    #[test]
    fn test_display_is_full_uuid_with_hyphens() {
        let id = ContextId::new();
        let displayed = id.to_string();
        // Standard UUID format: 8-4-4-4-12
        assert_eq!(displayed.len(), 36);
        assert_eq!(displayed.chars().filter(|c| *c == '-').count(), 4);
    }

    #[test]
    fn test_debug_shows_type_and_short() {
        let id = KernelId::new();
        let debug = format!("{:?}", id);
        assert!(debug.starts_with("KernelId("));
        assert!(debug.ends_with(')'));
        // The inner part is the 8-char short form
        let inner = &debug["KernelId(".len()..debug.len() - 1];
        assert_eq!(inner.len(), 8);
    }

    // ── Prefix resolution ───────────────────────────────────────────────

    #[test]
    fn test_resolve_exact_label() {
        let a = ContextId::new();
        let b = ContextId::new();
        let entries = vec![(a, Some("main")), (b, Some("debug"))];
        let result = resolve_context_prefix(entries.into_iter(), "main").unwrap();
        assert_eq!(result, a);
    }

    #[test]
    fn test_resolve_label_prefix() {
        let a = ContextId::new();
        let b = ContextId::new();
        let entries = vec![(a, Some("main-session")), (b, Some("debug"))];
        let result = resolve_context_prefix(entries.into_iter(), "main").unwrap();
        assert_eq!(result, a);
    }

    #[test]
    fn test_resolve_short_prefix() {
        let a = ContextId::new();
        let b = ContextId::new();
        let prefix = &a.short()[..6];
        let entries = vec![(a, None), (b, None)];
        let result = resolve_context_prefix(entries.into_iter(), prefix);
        match result {
            Ok(id) => assert_eq!(id, a),
            // Two entropy-tail shorts sharing a 6-char prefix is astronomically
            // unlikely but not impossible — tolerate the ambiguous verdict.
            Err(PrefixError::Ambiguous { .. }) => {}
            Err(e) => panic!("unexpected error: {}", e),
        }
    }

    #[test]
    fn test_resolve_by_full_id() {
        let a = ContextId::new();
        let b = ContextId::new();
        let entries = vec![(a, None), (b, None)];
        // A full id (as kj emits) round-trips through prefix resolution.
        let result = resolve_context_prefix(entries.into_iter(), &a.to_hex()).unwrap();
        assert_eq!(result, a);
    }

    #[test]
    fn test_resolve_no_match() {
        let a = ContextId::new();
        let entries = vec![(a, Some("main"))];
        let result = resolve_context_prefix(entries.into_iter(), "nonexistent");
        assert!(matches!(result, Err(PrefixError::NoMatch(_))));
    }

    #[test]
    fn test_resolve_ambiguous_label() {
        let a = ContextId::new();
        let b = ContextId::new();
        let entries = vec![(a, Some("main-1")), (b, Some("main-2"))];
        let result = resolve_context_prefix(entries.into_iter(), "main");
        assert!(matches!(result, Err(PrefixError::Ambiguous { .. })));
    }

    // ── From conversions ────────────────────────────────────────────────

    #[test]
    fn test_from_uuid() {
        let u = uuid::Uuid::now_v7();
        let id = ContextId::from(u);
        let back: uuid::Uuid = id.into();
        assert_eq!(u, back);
    }

    #[test]
    fn test_from_bytes_array() {
        let bytes: [u8; 16] = *ContextId::new().as_bytes();
        let id = PrincipalId::from(bytes);
        let back: [u8; 16] = id.into();
        assert_eq!(bytes, back);
    }

    #[test]
    fn test_from_conversions_preserve_identity() {
        let original = KernelId::new();
        let uuid: uuid::Uuid = original.into();
        let roundtripped = KernelId::from(uuid);
        assert_eq!(original, roundtripped);
    }

    #[test]
    fn test_board_id_roundtrip_and_display() {
        let id = BoardId::new();
        assert_eq!(id.short().len(), 8);
        assert_eq!(id.to_hex().len(), 32);
        assert_eq!(BoardId::from_bytes(*id.as_bytes()), id);
        assert_eq!(BoardId::try_from_slice(id.as_bytes()), Some(id));
        assert_eq!(BoardId::try_from_slice(&[0u8; 15]), None);
        assert_eq!(BoardId::parse(&id.to_hex()).unwrap(), id);
        assert_eq!(BoardId::parse(&id.to_string()).unwrap(), id);
        assert!(format!("{:?}", id).starts_with("BoardId("));
        let json = serde_json::to_string(&id).unwrap();
        let parsed: BoardId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, parsed);
        let cbor = crate::codec::encode(&id).unwrap();
        let decoded: BoardId = crate::codec::decode(&cbor).unwrap();
        assert_eq!(id, decoded);
    }
}
