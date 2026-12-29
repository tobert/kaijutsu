//! Shared identity and block types for Kaijutsu.
//!
//! This crate is the relational foundation: typed IDs, principals, blocks,
//! kernels, and context metadata. It has **no internal kaijutsu
//! dependencies** — a pure leaf crate that other crates build on.
//!
//! # Entity-Relationship Overview
//!
//! ```text
//! Kernel (KernelId) ← 会場, the meeting place
//!     └── founded by PrincipalId
//!     └── contains Context (ContextId, forks/threads/drifts)
//!
//! PrincipalId ← user, model, or system; the given name it reads as is
//!     `characters.name`, the kernel-owned sheet (docs/character.md)
//!     └── founds Kernel
//!     └── joins Kernel as peer
//!     └── creates Context (within a kernel)
//!     └── authors Block (BlockId = ContextId + PrincipalId + seq)
//!     └── opens Session (SessionId)
//!
//! Context (ContextId) ← conversation/workspace within a kernel
//!     └── parent_id forms fork/thread lineage
//!     └── drifts to/from sibling contexts
//!     └── owns BlockStore
//! ```
//!
//! # Key Types
//!
//! |-------------------|----------------------------------------------|
//! | Type              | Purpose                                      |
//! |-------------------|----------------------------------------------|
//! | [`Kernel`]        | Kernel birth certificate (founder + label)   |
//! | [`Context`]       | Context metadata (lineage + creator)         |
//! | [`Session`]       | Session birth certificate (who + where)      |
//! | [`PrincipalId`]   | Who (user, model, system) — the join key     |
//! | [`KernelId`]      | Which kernel instance                        |
//! | [`ContextId`]     | Which context (= document)                   |
//! | [`SessionId`]     | Which connection session                     |
//! | [`BlockId`]       | Unique block address (context + agent + seq) |
//! | [`BlockHeader`]   | Lightweight Copy-able subset for DAG indexing |
//! | [`BlockSnapshot`] | Serializable block state                     |
//! |-------------------|----------------------------------------------|

pub mod ask;
pub mod block;
pub mod codec;
pub mod context;
pub mod cost;
pub mod dag;
pub mod editor;
pub mod enums;
pub mod error_block;
pub mod ids;
pub mod kaishd;
pub mod kernel;

/// Only provider keys may open this SSH subsystem.
pub const SSH_KAISHD_SUBSYSTEM: &str = "kaijutsu-kaishd";
pub mod paths;
pub mod refusal;
pub mod session;
pub mod shell_envelope;
pub mod share;
pub mod summary;
pub mod tick;
pub mod timeout;
pub mod track;
pub mod vibe;
pub mod xr;

pub use vibe::ContextHud;

// Re-export kaish output types for structured tool results.
pub use kaish_types::output::{EntryType as OutputEntryType, OutputData, OutputNode};

/// SSH subsystem name for the interactive UI surface (`ui.capnp`).
pub const SSH_UI_SUBSYSTEM: &str = "kaijutsu-ui";

/// SSH subsystem name for root-person console administration (`console.capnp`).
/// Handshake-gated strictly to verified live `KeyRole::User` keys belonging to
/// a live root person (`characters.root = true`, not retired).
pub const SSH_CONSOLE_SUBSYSTEM: &str = "kaijutsu-console";

/// SSH subsystem name for approval-ledger control, automatic `mcp-<owner>`
/// session binding, and control-surface devices (`control.capnp`).
pub const SSH_CONTROL_SUBSYSTEM: &str = "kaijutsu-control";

/// SSH subsystem name for live audio/MIDI rig daemons (`audio.capnp`).
pub const SSH_AUDIO_SUBSYSTEM: &str = "kaijutsu-audio";

/// Reserved SSH subsystem name for video capture/display rigs (`video.capnp`).
pub const SSH_VIDEO_SUBSYSTEM: &str = "kaijutsu-video";

/// Legacy monolithic RPC subsystem retired in protocol v2. Kept only so tests
/// can verify the server rejects it with no privilege-restoring alias.
pub const SSH_RPC_SUBSYSTEM: &str = "kaijutsu-rpc";

/// SSH subsystem name for the SFTP file-transfer channel — the sibling of
/// [`SSH_UI_SUBSYSTEM`]. The server binds it to the `russh_sftp` adapter over
/// the kernel VFS (`kaijutsu-server/src/sftp.rs`); the client requests it on a
/// second session channel to read objects (`/v/cas/<hash>`) and browse `/v`.
/// Standard SSH name so off-the-shelf clients (`sftp`, `sshfs`) work too.
pub const SSH_SFTP_SUBSYSTEM: &str = "sftp";

/// SSH subsystem name for a client-offered share session (reverse SFTP: client
/// opens the channel, then serves local directories while the kernel acts as client).
pub const SSH_SHARE_SUBSYSTEM: &str = "kaijutsu-share";

/// Typed headset scene-control and inspection channel (`xr.capnp`).
pub const SSH_XR_SUBSYSTEM: &str = "kaijutsu-xr";

/// Protocol v2 wire versions — one independent version per subsystem schema.
/// `0` is always reserved for pre-versioned clients.
pub const UI_WIRE_VERSION: u32 = 1;
pub const CONSOLE_WIRE_VERSION: u32 = 1;
pub const CONTROL_WIRE_VERSION: u32 = 1;
pub const AUDIO_WIRE_VERSION: u32 = 1;
pub const VIDEO_WIRE_VERSION: u32 = 1;

/// XR wire version (bumped to 2 when typed scene commands replaced the
/// read-only rehearsal probe).
pub const XR_WIRE_VERSION: u32 = 2;

/// Primary interactive wire version alias ([`UI_WIRE_VERSION`]).
pub const WIRE_VERSION: u32 = UI_WIRE_VERSION;

/// Human-facing diagnosis for a `bindKernel` [`WIRE_VERSION`] mismatch
/// (caller must ensure `client_version != kernel_version`).
pub fn wire_version_mismatch_message(client_version: u32, kernel_version: u32) -> String {
    debug_assert_ne!(
        client_version, kernel_version,
        "wire_version_mismatch_message called on matching versions — nothing to diagnose"
    );
    if client_version < kernel_version {
        format!(
            "client wire version {client_version}, kernel wire version {kernel_version} — the \
             client is stale: rebuild it. A build artifact (e.g. `target/debug/kaijutsu-acp`) \
             can silently outlive a wire change without a rebuild to catch it."
        )
    } else {
        format!(
            "client wire version {client_version}, kernel wire version {kernel_version} — this \
             kernel is stale: deploy a kernel built from the client's revision. A build in \
             the checkout does not change the running service until it is installed \
             (docs/operating.md, \"Deploy workflow\")."
        )
    }
}

// Re-export primary types at crate root for convenience.
pub use block::{
    BlockEventFilter, BlockFilter, BlockFlowKind, BlockHeader, BlockId, BlockKind, BlockMetadata,
    BlockQuery, BlockSnapshot, BlockSnapshotBuilder, ContentType, DriftKind, ErrorCategory,
    ErrorPayload,
    ErrorSeverity, ErrorSpan, InputEdge, KIND_NAMES, LogLevel, MAX_DAG_DEPTH, NotificationKind,
    NotificationPayload, ROLE_NAMES, STATUS_NAMES,
    ProvenanceTag, ResourcePayload, Role, Status, StyleAttrs, StyleColor, StyleSpan, TaskStatus,
    TextReadRequest, TextReadResponse, TextReadSlice, ToolKind, VfsErrorKind, ERROR_DETAIL_HYDRATION_BUDGET,
    NOTIFICATION_DETAIL_HYDRATION_BUDGET, RESOURCE_CONTENT_HYDRATION_BUDGET,
    TOOL_CONTENT_HYDRATION_BUDGET, format_error_for_llm, format_error_payload_for_llm, format_notification_for_llm,
    format_resource_for_llm, format_task_for_llm, format_tool_content_envelope,
    format_tool_content_for_llm,
};
pub use error_block::IntoErrorPayload;
pub use summary::summarize_thinking;
pub use cost::format_micro_dollars;
pub use context::{Context, RING_SLOTS, fork_lineage};
pub use dag::ConversationDAG;
pub use enums::{BoardWritePolicy, ContextState, DocKind, ForkKind, TopicStatus};
pub use ids::{
    BackendId, BoardId, CastId, ContextId, KernelId, PresetId, PrincipalId, SessionId, TurnId,
    WorkspaceId,
};
pub use ids::{PrefixError, PrefixResolvable, resolve_context_prefix, resolve_prefix};
pub use kernel::Kernel;
pub use ask::{
    AskAnswerFailure, AskAnswerFailureKind, AskAnswered, AskDecision, AskDetail, AskEnv, AskFilter, AskOrigin, AskReassignment, AskSummary, AskVerdict, AskView, PrincipalRef,
    Remember, RememberResult, RememberScope,
};
pub use refusal::{AskRef, AskStatus, Refusal, RefusalKind};

/// How `kj context archive` begins the reason when its archive rc lifecycle
/// did not run to its end. The context stays live and a later archive may
/// succeed; every other refusal stands until something else changes.
pub const ARCHIVE_LIFECYCLE_FAULT: &str = "its archive lifecycle";
pub use session::Session;
pub use tick::{Span, Tick, TickDelta};
pub use timeout::TimeoutPolicy;
pub use track::{TrackId, TrackIdError};
pub use xr::{
    XrCommand, XrCommandOutcome, XrCommandReply, XrReactTone, XrRecenterMode, XrSceneState,
    XrStepDir,
};

/// Current time as Unix milliseconds. Canonical source — used by constructors
/// throughout the crate and by downstream crates (drift, kernel_db, rpc).
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0 is the "old client that predates the `wireVersion` field" sentinel
    /// (capnp's UInt32 struct default) — it must never collide with a real
    /// version, or the mismatch check in `bind_kernel` loses its footing.
    #[test]
    fn wire_version_is_non_zero() {
        assert_ne!(WIRE_VERSION, 0);
    }

    /// A stale client (lower version) must be told to rebuild ITSELF —
    /// never advised to touch the kernel, which is already correct.
    #[test]
    fn wire_version_mismatch_message_blames_stale_client() {
        let msg = wire_version_mismatch_message(0, 1);
        assert!(msg.contains('0'), "must name the client's version: {msg}");
        assert!(msg.contains('1'), "must name the kernel's version: {msg}");
        assert!(
            msg.contains("client is stale"),
            "must diagnose the client as stale: {msg}"
        );
        assert!(
            !msg.contains("kernel is stale"),
            "must not also blame the kernel, which is correct: {msg}"
        );
        assert!(
            !msg.contains("systemctl"),
            "must not tell the operator to restart a kernel that isn't the problem: {msg}"
        );
    }

    /// A stale kernel (lower version) must be told to rebuild+restart
    /// ITSELF — never advised that the client (already correct) needs
    /// rebuilding.
    #[test]
    fn wire_version_mismatch_message_blames_stale_kernel() {
        let msg = wire_version_mismatch_message(2, 1);
        assert!(msg.contains('2'), "must name the client's version: {msg}");
        assert!(msg.contains('1'), "must name the kernel's version: {msg}");
        assert!(
            msg.contains("kernel is stale"),
            "must diagnose the kernel as stale: {msg}"
        );
        assert!(
            !msg.contains("client is stale"),
            "must not also blame the client, which is correct: {msg}"
        );
    }
}
