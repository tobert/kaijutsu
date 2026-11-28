//! Standalone protocol crate for Claude Code's per-session peer messaging socket.
//!
//! Covers the `~/.claude/sessions/` registry, PID-reuse liveness check,
//! `<cross-session-message>` envelope grammar, NDJSON framing, client send,
//! and listening inbox.
//!
//! Security notes:
//! - Socket auth is not enforced by CC; directory/socket file modes (0700/0600) are the boundary.
//! - Inbound attribution is sender-asserted and unauthenticated.
//! - [`PeerToken`] omits `Debug`/`Display` and is read per-send without caching.
//! - Outgoing sends still emit the auth frame so future CC enforcement does not drop them silently.
//!
//! Near-miss attribution envelopes still deliver anonymously on CC's side, so
//! [`EnvelopeBuilder`] / [`Envelope::parse`] enforce the receiver's canonicalization
//! rules strictly.

pub mod client;
pub mod descriptor;
pub mod envelope;
pub mod error;
pub mod frame;
pub mod liveness;
pub mod server;

pub use client::{deliver, prepare, send_message, Prepared, SendOutcome};
pub use descriptor::{
    find_key_file, read_peer_token, resolve_target, scan_sessions_dir, default_sessions_dir,
    PeerToken, Scan, ScanError, Session, SessionDescriptor,
};
pub use envelope::{validate_message_body, Envelope, EnvelopeBuilder};
pub use error::{Error, Result};
pub use frame::{
    auth_frame_line, parse_line, user_frame_line, Incoming, IncomingUser, MessageId, OutgoingUser,
};
pub use liveness::{
    classify_reachability, parse_stat_starttime, probe_proc_starttime, ProcProbe, Reachable,
};
pub use server::{Inbox, ReceivedMessage};

/// The peer-protocol version this crate speaks. Descriptors advertising any
/// other value must be refused, not guessed at ([`Session::validate_sendable`]).
/// **[probed]**: 1 is the only value ever observed.
pub const SUPPORTED_PEER_PROTOCOL: u32 = 1;

/// Framing version emitted on the wire (`msgV`). Distinct from the
/// descriptor's `peerProtocol` — two version fields; a sender must check
/// both and fail closed on either. **[probed]**: 1.
pub const SUPPORTED_MSG_V: u64 = 1;

/// Claude Code release these wire claims were measured against.
pub const PROBED_AGAINST_CC: &str = "2.1.233";
