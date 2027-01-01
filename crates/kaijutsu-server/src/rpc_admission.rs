//! Wire admission boundary (`RpcGate`, tiers T0–T5) for the Cap'n Proto
//! subsystems.
//!
//! `KernelImpl` holds only an [`RpcGate`] and has no direct access to
//! `&Kernel`, `&SharedBlockStore`, `&KernelDb`, or `&ConnectionState`. Every
//! handler declares its tier by choosing one `admit_*` constructor, and each
//! guard exposes only the operations permitted at that tier.
//!
//! Mutating facade checks bind the required [`FacadeReq`] directly to the
//! operation helper (`FacadeReq` has no `None` variant), so a caller cannot
//! drop a facade check by passing an empty requirement.
//!
//! ## Active RPC inventory
//!
//! See [`RPC_INVENTORY`] for the machine-checked table covering every active
//! ordinal in the subsystem schemas under `schema/`, its target tier, returned
//! capability, and accepted callback interface.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use kaijutsu_kernel::drift::StagedDrift;
use kaijutsu_kernel::kernel_db::{ContextRow, KernelDb};
use kaijutsu_kernel::mcp::{CallContext, Capability};
use kaijutsu_kernel::runtime::context_shell::ShellPolicy;
use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, InputRefusal};
use kaijutsu_kernel::runtime::interactive::ShellSource;
use kaijutsu_kernel::runtime::structured::ExecutedKj;
use kaijutsu_kernel::{Kernel, VfsOps};
use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId, VfsErrorKind};

use crate::console_assist_wire::{self, Reader};
use crate::rpc::{ConnectionState, DisconnectToken, SharedKernel};

/// Admission tier recorded in [`RPC_INVENTORY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcTier {
    /// T0: authenticated liveness and principal-scoped metadata only.
    T0,
    /// T1: concealed reads (`Reader::may_read`, `hidden_contexts`, `conceal_*`).
    T1,
    /// T2: `may_read` plus `own_seat` or `OwnerUserKey`, plus bound facade/capability.
    T2,
    /// T3: verified live `KeyRole::User` key for `live_lineage_root(ctx)`.
    T3,
    /// T3b: `consoleAssist*` verified live `KeyRole::User` owning the root console.
    T3b,
    /// T4: kernel-wide ledger actor pairing `principal` with live `is_user_key()`.
    T4,
    /// T5: verified live `audio/<host>` character or live `KeyRole::User` rig authority.
    T5,
}

/// One active RPC method in a subsystem schema under `schema/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcInventoryEntry {
    pub interface: &'static str,
    pub ordinal: u16,
    pub method: &'static str,
    pub tier: RpcTier,
    pub returns_capability: Option<&'static str>,
    pub callback: Option<&'static str>,
    pub notes: &'static str,
}

/// Complete inventory of all active RPC methods across every
/// standalone subsystem schema (`ui.capnp`, `console.capnp`, `control.capnp`,
/// `audio.capnp`, `video.capnp`, `xr.capnp`).
pub const RPC_INVENTORY: &[RpcInventoryEntry] = &[
    // UiWorld (2 active)
    RpcInventoryEntry { interface: "UiWorld", ordinal: 0, method: "whoami", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "authenticated principal metadata" },
    RpcInventoryEntry { interface: "UiWorld", ordinal: 1, method: "bindUi", tier: RpcTier::T0, returns_capability: Some("UiKernel"), callback: None, notes: "refuses another PROTOCOL_MAJOR" },
    // Vfs (5 active, on kaijutsu-ui)
    RpcInventoryEntry { interface: "Vfs", ordinal: 0, method: "read", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "admit_cas_read on /v/cas" },
    RpcInventoryEntry { interface: "Vfs", ordinal: 1, method: "write", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "live ConfigReach + OwnerUserKey (#21)" },
    RpcInventoryEntry { interface: "Vfs", ordinal: 2, method: "create", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "live ConfigReach + OwnerUserKey (#21)" },
    RpcInventoryEntry { interface: "Vfs", ordinal: 3, method: "snapshot", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "VFS snapshot" },
    RpcInventoryEntry { interface: "Vfs", ordinal: 4, method: "getattr", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "VFS metadata" },
    // UiKernel (48 active: @0..@47)
    RpcInventoryEntry { interface: "UiKernel", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness only" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 1, method: "shellExecute", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "FacadeReq::Shell" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 2, method: "getContextCwd", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read (#4)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 3, method: "setContextCwd", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "may_read + own_seat/owner (#15)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 4, method: "vfs", tier: RpcTier::T0, returns_capability: Some("Vfs"), callback: None, notes: "returns Vfs capability" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 5, method: "getToolSchemas", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "joined context + may_read + own_seat/owner (#8)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 6, method: "prompt", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "FacadeReq::SubmitInput (#17)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 7, method: "listContexts", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "hidden_contexts filter; own listed live root for verified user key" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 8, method: "joinContext", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read before join/heal (#7)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 9, method: "getContextId", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read on active context (#7)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 10, method: "resolveContextLabel", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read opaque found=false (#1)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 11, method: "setLastContext", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "keyed by (principal, clientId) (#9)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 12, method: "getClientView", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "keyed by (principal, clientId) (#9)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 13, method: "getBlocks", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read + conceal_blocks" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 14, method: "getContextVersion", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 15, method: "turnInFlight", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read (#3)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 16, method: "subscribeBlocksFiltered", tier: RpcTier::T1, returns_capability: None, callback: Some("BlockEvents"), notes: "per-event may_read + conceal" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 17, method: "subscribeContext", tier: RpcTier::T1, returns_capability: None, callback: Some("ContextObserver"), notes: "open + per-event may_read + conceal" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 18, method: "setBlockExcluded", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "may_read + own_seat/owner + require_curatable (#13)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 19, method: "moveBlock", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "may_read + own_seat/owner + require_curatable (#14)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 20, method: "authorBlock", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey; separate gate_session_mirror path for session-shaped authors" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 21, method: "completeBlock", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "may_read + own_seat/owner (#12)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 22, method: "interruptContext", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "may_read + own_seat/owner" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 23, method: "subscribeTurnEvents", tier: RpcTier::T1, returns_capability: None, callback: Some("TurnEvents"), notes: "per-event may_read" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 24, method: "editInput", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "FacadeReq::EditInput" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 25, method: "getInputState", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read (#5)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 26, method: "submitInput", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "FacadeReq::SubmitInput (+ Shell facade if shell mode)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 27, method: "driftQueue", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "per-row may_read + target/owner/sender authz (#10)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 28, method: "driftCancel", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "per-row may_read + target/owner/sender authz (#10)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 29, method: "getConfig", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "canonical /config read" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 30, method: "attachPeer", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "principal from connection" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 31, method: "listPeers", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "live peer registry" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 32, method: "detachPeer", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "principal from connection" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 33, method: "editorOpen", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "opener-owned; live ConfigReach attached (#19)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 34, method: "editorKeys", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "pre-edit Capability::Editor + live ConfigReach (#19)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 35, method: "editorState", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "actor-checked" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 36, method: "editorSave", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "opener + ConfigReach" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 37, method: "editorQuit", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "opener-checked" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 38, method: "subscribeEditor", tier: RpcTier::T0, returns_capability: None, callback: Some("EditorEvents"), notes: "per-event principal filter (includes onEditorOpen)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 39, method: "editorInsert", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "pre-edit Capability::Editor + live ConfigReach (#19)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 40, method: "registersPut", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "principal-scoped" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 41, method: "registersGet", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "principal-scoped" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 42, method: "listTracks", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "live beat tracks" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 43, method: "executeKj", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "refuses kj::person and root-console admin verbs (must use kaijutsu-console)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 44, method: "getKjCommandCatalog", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "may_read (#6)" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 45, method: "listSkills", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "joined context + may_read + own_seat/owner" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 46, method: "readSkill", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "joined context + may_read + own_seat/owner" },
    RpcInventoryEntry { interface: "UiKernel", ordinal: 47, method: "readText", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "admit_context_read before & after waitMs + held/isolated redaction (gen=0)" },
    // ConsoleWorld (2 active, kaijutsu-console — live root KeyRole::User only)
    RpcInventoryEntry { interface: "ConsoleWorld", ordinal: 0, method: "whoami", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "authenticated principal metadata" },
    RpcInventoryEntry { interface: "ConsoleWorld", ordinal: 1, method: "bindConsole", tier: RpcTier::T3, returns_capability: Some("Console"), callback: None, notes: "refuses another PROTOCOL_MAJOR" },
    // Console (11 active: @0..@10)
    RpcInventoryEntry { interface: "Console", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness only" },
    RpcInventoryEntry { interface: "Console", ordinal: 1, method: "executeKj", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "root-console kj execution including kj::person & admin verbs" },
    RpcInventoryEntry { interface: "Console", ordinal: 2, method: "declareContextMcpServers", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey host stdio MCP declaration" },
    RpcInventoryEntry { interface: "Console", ordinal: 3, method: "replAttach", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey" },
    RpcInventoryEntry { interface: "Console", ordinal: 4, method: "replExec", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey + FacadeReq::Shell (typed FacadeDenied on ReadOnly)" },
    RpcInventoryEntry { interface: "Console", ordinal: 5, method: "replInterrupt", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey on running_context" },
    RpcInventoryEntry { interface: "Console", ordinal: 6, method: "replReset", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "OwnerUserKey on running_context" },
    RpcInventoryEntry { interface: "Console", ordinal: 7, method: "assistStatus", tier: RpcTier::T3b, returns_capability: None, callback: None, notes: "gate_console" },
    RpcInventoryEntry { interface: "Console", ordinal: 8, method: "assistSubmit", tier: RpcTier::T3b, returns_capability: None, callback: None, notes: "gate_console" },
    RpcInventoryEntry { interface: "Console", ordinal: 9, method: "assistDecide", tier: RpcTier::T3b, returns_capability: None, callback: None, notes: "gate_proposal" },
    RpcInventoryEntry { interface: "Console", ordinal: 10, method: "assistStop", tier: RpcTier::T3b, returns_capability: None, callback: None, notes: "gate_console" },
    RpcInventoryEntry { interface: "Console", ordinal: 11, method: "submitShellDraft", tier: RpcTier::T3, returns_capability: None, callback: None, notes: "live own root console + OwnerUserKey + SubmitInput and Shell facades" },
    // ControlWorld (2 active, kaijutsu-control)
    RpcInventoryEntry { interface: "ControlWorld", ordinal: 0, method: "whoami", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "authenticated principal metadata" },
    RpcInventoryEntry { interface: "ControlWorld", ordinal: 1, method: "bindControl", tier: RpcTier::T0, returns_capability: Some("Control"), callback: None, notes: "refuses another PROTOCOL_MAJOR" },
    // Control (7 active: @0..@6)
    RpcInventoryEntry { interface: "Control", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness only" },
    RpcInventoryEntry { interface: "Control", ordinal: 1, method: "listAsks", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "conceal_asks" },
    RpcInventoryEntry { interface: "Control", ordinal: 2, method: "getAsk", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "conceal_ask_detail" },
    RpcInventoryEntry { interface: "Control", ordinal: 3, method: "decideAsk", tier: RpcTier::T4, returns_capability: None, callback: None, notes: "live is_user_key() + conceal_asks" },
    RpcInventoryEntry { interface: "Control", ordinal: 4, method: "escalateAsk", tier: RpcTier::T4, returns_capability: None, callback: None, notes: "live is_user_key() + conceal_asks" },
    RpcInventoryEntry { interface: "Control", ordinal: 5, method: "subscribeLedgerEvents", tier: RpcTier::T1, returns_capability: None, callback: Some("LedgerEvents"), notes: "per-push conceal_asks" },
    RpcInventoryEntry { interface: "Control", ordinal: 6, method: "bindSession", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "live root owner + live non-root enrolled agent; mcp-<owner> placement" },
    // AudioWorld (2 active, kaijutsu-audio — verified live audio/<host> rigs)
    RpcInventoryEntry { interface: "AudioWorld", ordinal: 0, method: "whoami", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "authenticated principal metadata" },
    RpcInventoryEntry { interface: "AudioWorld", ordinal: 1, method: "bindAudio", tier: RpcTier::T5, returns_capability: Some("Audio"), callback: None, notes: "refuses another PROTOCOL_MAJOR" },
    // Audio (11 active: @0..@10)
    RpcInventoryEntry { interface: "Audio", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness only" },
    RpcInventoryEntry { interface: "Audio", ordinal: 1, method: "listTracks", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "live beat tracks" },
    RpcInventoryEntry { interface: "Audio", ordinal: 2, method: "commitCapture", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "admit_audio_capture: live rig + may_read + FacadeReq::CommitCapture" },
    RpcInventoryEntry { interface: "Audio", ordinal: 3, method: "reportClockEstimate", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "live audio/<host> or OwnerUserKey" },
    RpcInventoryEntry { interface: "Audio", ordinal: 4, method: "reportMidiPresence", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "admit_rig" },
    RpcInventoryEntry { interface: "Audio", ordinal: 5, method: "reportAudioInventory", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "verified live audio/<host> identity" },
    RpcInventoryEntry { interface: "Audio", ordinal: 6, method: "attachAudioNode", tier: RpcTier::T5, returns_capability: None, callback: Some("AudioNodeCommands"), notes: "verified live audio/<host> identity" },
    RpcInventoryEntry { interface: "Audio", ordinal: 7, method: "subscribeAudioEvents", tier: RpcTier::T5, returns_capability: None, callback: Some("AudioEvents"), notes: "admit_rig + timing-only topics + per-event standing/may_read" },
    RpcInventoryEntry { interface: "Audio", ordinal: 8, method: "readAudioConfig", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "admit_rig + strict allowlist (/config/midi/**, audio/metronome.toml, /v/cas/**)" },
    RpcInventoryEntry { interface: "Audio", ordinal: 9, method: "listMidiProfiles", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "admit_rig + /config/midi/devices snapshot" },
    RpcInventoryEntry { interface: "Audio", ordinal: 10, method: "openCas", tier: RpcTier::T5, returns_capability: Some("AudioCasReader"), callback: None, notes: "audited digest admission before object metadata" },
    RpcInventoryEntry { interface: "AudioCasReader", ordinal: 0, method: "read", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "pinned digest, bounded range, live rig and revision grant recheck" },
    // VideoWorld & Video (3 active, kaijutsu-video reserved)
    RpcInventoryEntry { interface: "VideoWorld", ordinal: 0, method: "whoami", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "authenticated principal metadata" },
    RpcInventoryEntry { interface: "VideoWorld", ordinal: 1, method: "bindVideo", tier: RpcTier::T0, returns_capability: Some("Video"), callback: None, notes: "refuses another PROTOCOL_MAJOR" },
    RpcInventoryEntry { interface: "Video", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness only" },
    // XrHost & XrSession (4 active, kaijutsu-xr)
    RpcInventoryEntry { interface: "XrHost", ordinal: 0, method: "probe", tier: RpcTier::T0, returns_capability: None, callback: Some("Headset"), notes: "one-shot XR SceneState inspection" },
    RpcInventoryEntry { interface: "XrHost", ordinal: 1, method: "attachHeadset", tier: RpcTier::T2, returns_capability: Some("XrSession"), callback: Some("Headset"), notes: "registers Headset in Kernel::xr_registry with RAII drop guard" },
    RpcInventoryEntry { interface: "XrSession", ordinal: 0, method: "ping", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "liveness + live standing re-check" },
    RpcInventoryEntry { interface: "XrSession", ordinal: 1, method: "reportChoiceSelected", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "live standing + issued cue validation + may_read target context" },
    // Server -> Client callbacks (28 methods across 8 interfaces)
    RpcInventoryEntry { interface: "ContextObserver", ordinal: 0, method: "onContextChanged", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "ContextObserver", ordinal: 1, method: "onTerminated", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 0, method: "onBlockInserted", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 1, method: "onBlockDeleted", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 2, method: "onBlockCollapsed", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 3, method: "onBlockMoved", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 4, method: "onBlockStatusChanged", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 5, method: "onContextSwitched", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 6, method: "onBlockExcludedChanged", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 7, method: "onBlockMetadataChanged", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 8, method: "onBlockOutputChanged", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 9, method: "onSubscriptionTerminated", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 10, method: "onRenderCue", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "passive read-only timing cue on kaijutsu-ui (may_read)" },
    RpcInventoryEntry { interface: "BlockEvents", ordinal: 11, method: "onBeatSync", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "passive read-only beat sync on kaijutsu-ui (may_read)" },
    RpcInventoryEntry { interface: "EditorEvents", ordinal: 0, method: "onEditorState", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "EditorEvents", ordinal: 1, method: "onEditorClosed", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "EditorEvents", ordinal: 2, method: "onRegisterWrite", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "EditorEvents", ordinal: 3, method: "onEditorOpen", tier: RpcTier::T0, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "TurnEvents", ordinal: 0, method: "onTurnCompleted", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "TurnEvents", ordinal: 1, method: "onTurnFailed", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "TurnEvents", ordinal: 2, method: "onTurnStarted", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-ui" },
    RpcInventoryEntry { interface: "LedgerEvents", ordinal: 0, method: "onAsks", tier: RpcTier::T1, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-control" },
    RpcInventoryEntry { interface: "AudioNodeCommands", ordinal: 0, method: "request", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-audio" },
    RpcInventoryEntry { interface: "AudioEvents", ordinal: 0, method: "onRenderCue", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-audio" },
    RpcInventoryEntry { interface: "AudioEvents", ordinal: 1, method: "onBeatSync", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-audio" },
    RpcInventoryEntry { interface: "AudioEvents", ordinal: 2, method: "exchange", tier: RpcTier::T5, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-audio" },
    RpcInventoryEntry { interface: "Headset", ordinal: 0, method: "inspect", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-xr" },
    RpcInventoryEntry { interface: "Headset", ordinal: 1, method: "applyCommand", tier: RpcTier::T2, returns_capability: None, callback: None, notes: "server->client callback on kaijutsu-xr" },
];

/// Required Ring 2 facade check bound to an operation helper.
/// Deliberately has no `None` variant so mutating callers cannot drop a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FacadeReq {
    Shell,
    SubmitInput,
    EditInput,
    CommitCapture,
}

impl FacadeReq {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            FacadeReq::Shell => "shell",
            FacadeReq::SubmitInput => "submit_input",
            FacadeReq::EditInput => "edit_input",
            FacadeReq::CommitCapture => "commit_capture",
        }
    }
}

/// Refusal returned by `admit_*` constructors when admission fails.
#[derive(Debug)]
pub(crate) enum WireAdmissionError {
    /// Ring 1 / principal / ownership denial (wire refusal value).
    Refused(kaijutsu_types::Refusal),
    /// Hard Cap'n Proto RPC error (opaque "context not found" or fault).
    Rpc(capnp::Error),
}

impl WireAdmissionError {
    pub(crate) fn input_refused() -> Self {
        Self::Refused(console_assist_wire::input_refusal())
    }

    pub(crate) fn into_capnp(self) -> capnp::Error {
        match self {
            Self::Refused(r) => capnp::Error::failed(r.reason),
            Self::Rpc(e) => e,
        }
    }
}

/// Single admission gate owned by `KernelImpl`.
///
/// Fields are private so no RPC handler can read `&Kernel`,
/// `&SharedBlockStore`, or `&KernelDb` without going through a tier guard.
#[derive(Clone)]
pub(crate) struct RpcGate {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
}

impl RpcGate {
    pub(crate) fn new(kernel: SharedKernel, connection: Rc<RefCell<ConnectionState>>) -> Self {
        Self { kernel, connection }
    }

    fn reader(&self) -> Reader {
        Reader::of(&self.connection.borrow())
    }

    fn may_read_context(&self, ctx: ContextId) -> Result<(), capnp::Error> {
        self.reader()
            .may_read(&self.kernel.kernel, ctx)
            .map_err(|_| capnp::Error::failed(kaijutsu_kernel::BlockStoreError::DocumentNotFound(ctx).to_string()))
    }

    fn may_act_context(&self, ctx: ContextId) -> Result<(), InputRefusal> {
        let conn = self.connection.borrow();
        console_assist_wire::gate_shell(&conn, &self.kernel.kernel, ctx)
    }

    fn principal_owns_or_performs_drift(&self, drift: &StagedDrift) -> bool {
        let conn = self.connection.borrow();
        if self.reader().may_read(&self.kernel.kernel, drift.target_ctx).is_err() {
            return false;
        }
        drift.staged_by == conn.principal
            || console_assist_wire::gate_shell(&conn, &self.kernel.kernel, drift.target_ctx).is_ok()
    }

    async fn check_facade(&self, ctx: ContextId, facade: FacadeReq) -> Result<Option<ShellPolicy>, WireAdmissionError> {
        match facade {
            FacadeReq::Shell => match self.kernel.kernel.broker().check_shell_facade(&ctx).await {
                Ok(policy) => Ok(Some(policy)),
                Err(e) => match e.as_refusal() {
                    Some(r) => Err(WireAdmissionError::Refused(r)),
                    None => Err(WireAdmissionError::Rpc(capnp::Error::failed(format!("shell: {e}")))),
                },
            },
            other => match self.kernel.kernel.broker().check_facade(&ctx, other.as_str()).await {
                Ok(()) => Ok(None),
                Err(e) => match e.as_refusal() {
                    Some(r) => Err(WireAdmissionError::Refused(r)),
                    None => Err(WireAdmissionError::Rpc(capnp::Error::failed(format!("{}: {e}", other.as_str())))),
                },
            },
        }
    }

    // --- T0: liveness and principal-scoped metadata ---

    pub(crate) fn admit_liveness(&self) -> LivenessGuard<'_> {
        LivenessGuard { gate: self }
    }

    /// Re-verify live `kaijutsu-console` standing (live root `KeyRole::User`) on
    /// an open Console channel before granting console-level execution.
    pub(crate) fn verify_live_console_standing(&self) -> Result<(), WireAdmissionError> {
        let reader = self.reader();
        if !reader.is_user_key() {
            return Err(WireAdmissionError::Refused(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied,
                reason: "kaijutsu-console standing revoked: requires a live user key".into(),
                subject: "kaijutsu-console".into(),
                ask: None,
                remedy: Some("reconnect with a live root user key on kaijutsu-console".into()),
            }));
        }
        let principal = self.connection.borrow().principal;
        let live_person = matches!(
            self.kernel.kernel_db.lock().is_live_person(principal),
            Ok(true)
        );
        if !live_person {
            return Err(WireAdmissionError::Refused(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied,
                reason: "kaijutsu-console standing revoked: principal is no longer a live root person".into(),
                subject: "kaijutsu-console".into(),
                ask: None,
                remedy: None,
            }));
        }
        Ok(())
    }

    /// Re-verify live `kaijutsu-control` write/decision standing (`KeyRole::User`
    /// or live enrolled `KeyRole::Agent` / `KeyRole::Device`; never unenrolled
    /// device keys or `KeyRole::Unknown`) on an open Control channel.
    pub(crate) fn verify_live_control_standing(&self, rpc: &str) -> Result<(), capnp::Error> {
        if !self.reader().has_live_control_standing() {
            return Err(capnp::Error::failed(format!(
                "{rpc}: kaijutsu-control standing revoked (requires a live user key or enrolled agent/device key)"
            )));
        }
        Ok(())
    }

    /// Re-verify live `kaijutsu-control` read standing (also admits a live root
    /// person's own unenrolled `KeyRole::Device` key for concealed ask reads,
    /// without granting `decideAsk`/`escalateAsk` or `bindSession`).
    pub(crate) fn verify_live_control_read_standing(&self, rpc: &str) -> Result<(), capnp::Error> {
        let ok = self
            .reader()
            .has_live_control_standing_with_db(&self.kernel.kernel_db.lock());
        if !ok {
            return Err(capnp::Error::failed(format!(
                "{rpc}: kaijutsu-control standing revoked (requires a live user key, enrolled agent/device key, or live root person's device key)"
            )));
        }
        Ok(())
    }

    /// Automatic `mcp-<owner>` session binding over `kaijutsu-control`.
    /// Resolves the live owner (`conn.principal` for `User`, or live enrolled
    /// owner from `auth.db` for `Agent`/`Device`), enforces live Control role
    /// standing (never `KeyRole::Unknown`), `sheet.is_live_root()` on the owner
    /// and live non-root on enrolled agents, locates that owner's root console,
    /// and dispatches `kj session attach`.
    pub(crate) async fn control_bind_session(
        &self,
        argv: &[String],
    ) -> Result<(ContextId, String, PrincipalId, bool), String> {
        let reader = self.reader();
        if !reader.has_live_control_standing() {
            return Err("bindSession requires a live user key or enrolled agent/device key".to_string());
        }
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            (conn.principal, conn.session_id)
        };
        let is_user = reader.is_user_key();
        let owner = if is_user {
            principal
        } else if let Some(owner) = reader.enrolled_owner() {
            owner
        } else {
            return Err("bindSession requires a live user key or enrolled agent/device key".to_string());
        };
        let console_ctx = {
            let db = self.kernel.kernel_db.lock();
            if !is_user {
                let caller_sheet = db
                    .get_character(principal)
                    .map_err(|e| format!("failed to read caller character: {e}"))?
                    .ok_or_else(|| "enrolled caller has no character sheet".to_string())?;
                if caller_sheet.root || caller_sheet.retired_at.is_some() {
                    return Err("bindSession requires a live non-root character for enrolled agent/device keys".to_string());
                }
            }
            let owner_sheet = db
                .get_character(owner)
                .map_err(|e| format!("failed to read owner character: {e}"))?
                .ok_or_else(|| "owner character does not exist".to_string())?;
            if !owner_sheet.is_live_root() {
                return Err("bindSession owner is not a live root person".to_string());
            }
            owner_sheet
                .root_ctx
                .ok_or_else(|| "owner character has no root console".to_string())?
        };
        let reviewer = crate::rpc::context_reviewer_for(&self.kernel, console_ctx, principal).await;
        let identity = kaijutsu_kernel::runtime::context_shell::ShellIdentity {
            requester: principal,
            performer: principal,
            reviewer,
            context: console_ctx,
            session: session_id,
        };
        match kaijutsu_kernel::runtime::structured::execute_kj(&self.kernel.kernel, identity, argv, true).await? {
            Ok(executed) => {
                if executed.exit_code != 0 {
                    let detail = if !executed.stderr.trim().is_empty() {
                        executed.stderr.trim().to_string()
                    } else {
                        executed.stdout.trim().to_string()
                    };
                    return Err(detail);
                }
                let data = executed.data.as_ref();
                let ctx_hex = data
                    .and_then(|d| d.get("context_id"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("session attach returned no context_id: {}", executed.stdout))?;
                let ctx = ContextId::parse(ctx_hex)
                    .map_err(|e| format!("invalid context_id '{ctx_hex}': {e}"))?;
                let label = data
                    .and_then(|d| d.get("label"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let created = data
                    .and_then(|d| d.get("created"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                Ok((ctx, label, owner, created))
            }
            Err(r) => Err(r.reason),
        }
    }

    // --- T1: global and per-context concealed reads ---

    pub(crate) fn admit_global_read(&self) -> GlobalReadGuard<'_> {
        GlobalReadGuard { gate: self }
    }

    pub(crate) fn admit_context_read(&self, ctx: ContextId) -> Result<ContextReadGuard<'_>, capnp::Error> {
        self.may_read_context(ctx)?;
        Ok(ContextReadGuard { gate: self, ctx })
    }

    pub(crate) fn admit_joined_context_read(&self) -> Result<ContextReadGuard<'_>, capnp::Error> {
        let ctx = self.connection.borrow().require_context()?;
        self.admit_context_read(ctx)
    }

    // --- T2: context-or-owner execution ---

    /// Non-facade T2 mutation/query guard (`completeBlock`, `setBlockExcluded`,
    /// `moveBlock`, `setContextCwd`, `interruptContext`, `getToolSchemas`, skills).
    pub(crate) fn admit_context_or_owner(&self, ctx: ContextId) -> Result<ContextActGuard, WireAdmissionError> {
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        if self.may_act_context(ctx).is_err() {
            return Err(WireAdmissionError::input_refused());
        }
        Ok(ContextActGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal: self.connection.borrow().principal,
            session_id: self.connection.borrow().session_id,
            shell_policy: None,
        })
    }

    pub(crate) fn admit_joined_context_or_owner(&self) -> Result<ContextActGuard, WireAdmissionError> {
        let ctx = self.connection.borrow().require_context().map_err(WireAdmissionError::Rpc)?;
        self.admit_context_or_owner(ctx)
    }

    /// Facade-bound T2 guard (`shellExecute`, `commitCapture`).
    pub(crate) async fn admit_context_facade(
        &self,
        ctx: ContextId,
        facade: FacadeReq,
    ) -> Result<ContextActGuard, WireAdmissionError> {
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        if self.may_act_context(ctx).is_err() {
            return Err(WireAdmissionError::input_refused());
        }
        let shell_policy = self.check_facade(ctx, facade).await?;
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            (conn.principal, conn.session_id)
        };
        Ok(ContextActGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal,
            session_id,
            shell_policy,
        })
    }

    /// T5 guard for `Audio.commitCapture`: a live rig, plus
    /// `may_read_context(ctx)` and `FacadeReq::CommitCapture`. The rig need not
    /// perform the context.
    pub(crate) async fn admit_audio_capture(
        &self,
        ctx: ContextId,
    ) -> Result<ContextActGuard, WireAdmissionError> {
        let reader = self.reader();
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            (conn.principal, conn.session_id)
        };
        let live_rig = {
            let reader = reader.clone();
            let db = self.kernel.kernel_db.clone();
            tokio::task::spawn_blocking(move || {
                is_live_rig(&reader, &db, principal)
            })
            .await
            .unwrap_or(false)
        };
        if !live_rig {
            return Err(WireAdmissionError::input_refused());
        }
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        let shell_policy = self.check_facade(ctx, FacadeReq::CommitCapture).await?;
        Ok(ContextActGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal,
            session_id,
            shell_policy,
        })
    }

    /// T2 guard for `executeKj`: separates T0 help and T1 quiet reads from
    /// T2 shell-facade-gated commands (including enrolled seat bootstrap).
    /// When `on_console == false` (`UiKernel.executeKj`), refuses any verb
    /// requiring a person (`kj::person`) or root-console administration.
    pub(crate) async fn admit_execute_kj(
        &self,
        ctx: ContextId,
        argv: &[String],
        quiet: bool,
        on_console: bool,
    ) -> Result<KjAdmission, WireAdmissionError> {
        if quiet && kaijutsu_kernel::kj::effect::is_help_request(argv) {
            return Ok(KjAdmission::Help);
        }
        if !on_console
            && let Some(leaf) = kaijutsu_kernel::kj::person::requires_console_subsystem(argv)
        {
            return Err(WireAdmissionError::Refused(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied,
                reason: format!(
                    "kj {leaf} requires the kaijutsu-console subsystem and cannot run on kaijutsu-ui"
                ),
                subject: format!("kj {leaf}"),
                ask: None,
                remedy: Some("run via kaijutsu-console with a live root user key".into()),
            }));
        }
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            (conn.principal, conn.session_id)
        };
        if quiet && kaijutsu_kernel::kj::effect::needs_no_context_authority(argv) {
            return Ok(KjAdmission::Execute(ContextActGuard {
                kernel: self.kernel.clone(),
                connection: self.connection.clone(),
                ctx,
                principal,
                session_id,
                shell_policy: None,
            }));
        }
        let (is_shell_caller, is_console_owner, is_bootstrap) = {
            let conn = self.connection.borrow();
            (
                console_assist_wire::gate_shell(&conn, &self.kernel.kernel, ctx).is_ok(),
                on_console && console_assist_wire::gate_input(&conn, &self.kernel.kernel, ctx).is_ok(),
                console_assist_wire::gate_seat_bootstrap(&conn, &self.kernel.kernel, ctx, argv).is_ok(),
            )
        };
        if !is_shell_caller && !is_bootstrap {
            return Err(WireAdmissionError::input_refused());
        }
        // Enrolled seat bootstrap and quiet verified `OwnerUserKey` console calls
        // (`kaijutsu-console`) run without requiring the target context itself
        // to grant `facade:shell` (e.g. observer seats like `chomosuke`). Non-quiet
        // `executeKj` always checks `FacadeReq::Shell`.
        let shell_policy = if is_shell_caller && !(quiet && is_console_owner) {
            self.check_facade(ctx, FacadeReq::Shell).await?
        } else {
            None
        };
        Ok(KjAdmission::Execute(ContextActGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal,
            session_id,
            shell_policy,
        }))
    }

    /// T2 per-target authorization for `driftCancel`.
    pub(crate) fn admit_drift_cancel(&self, staged_id: u64) -> DriftCancelGuard<'_> {
        DriftCancelGuard { gate: self, staged_id }
    }

    /// T2 editor guard (`Capability::Editor` and `ConfigReach` before the edit).
    pub(crate) fn admit_editor(&self) -> EditorGuard {
        EditorGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
        }
    }

    // --- T3: verified live OwnerUserKey input (distinct from mirror & bootstrap) ---

    pub(crate) async fn admit_owner_input(
        &self,
        ctx: ContextId,
        facade: FacadeReq,
    ) -> Result<OwnerInputGuard, WireAdmissionError> {
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        {
            let conn = self.connection.borrow();
            if console_assist_wire::gate_input(&conn, &self.kernel.kernel, ctx).is_err() {
                return Err(WireAdmissionError::input_refused());
            }
        }
        let shell_policy = self.check_facade(ctx, facade).await?;
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            (conn.principal, conn.session_id)
        };
        Ok(OwnerInputGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal,
            session_id,
            shell_policy,
        })
    }

    fn verify_own_root_console(&self, ctx: ContextId) -> Result<(), WireAdmissionError> {
        self.verify_live_console_standing()?;
        let principal = self.connection.borrow().principal;
        if !matches!(self.kernel.kernel_db.lock().owns_live_root_console(principal, ctx), Ok(true)) {
            return Err(WireAdmissionError::input_refused());
        }
        Ok(())
    }

    /// Admit only the current console of the person behind this Console channel.
    pub(crate) async fn admit_console_draft(&self, ctx: ContextId) -> Result<ConsoleDraftGuard, WireAdmissionError> {
        self.verify_own_root_console(ctx)?;
        let input = self.admit_owner_input(ctx, FacadeReq::SubmitInput).await?;
        let policy = self.check_facade(ctx, FacadeReq::Shell).await?
            .ok_or_else(|| WireAdmissionError::Rpc(capnp::Error::failed("missing shell facade admission".into())))?;
        self.verify_own_root_console(ctx)?;
        Ok(ConsoleDraftGuard { input, policy })
    }

    /// T3 guard for `replAttach` / `replInterrupt` / `replReset` (no execution).
    pub(crate) fn admit_repl_owner(&self, ctx: ContextId) -> Result<OwnerInputGuard, WireAdmissionError> {
        self.may_read_context(ctx).map_err(WireAdmissionError::Rpc)?;
        let (principal, session_id) = {
            let conn = self.connection.borrow();
            if console_assist_wire::gate_input(&conn, &self.kernel.kernel, ctx).is_err() {
                return Err(WireAdmissionError::input_refused());
            }
            (conn.principal, conn.session_id)
        };
        Ok(OwnerInputGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
            principal,
            session_id,
            shell_policy: None,
        })
    }

    /// Resolve a live REPL owned by this connection and gate its current
    /// `running_context()` with `OwnerUserKey` (plus `FacadeReq::Shell` for exec).
    pub(crate) async fn admit_repl_exec(
        &self,
        repl_id: kaijutsu_kernel::repl::ReplId,
    ) -> Result<(Arc<kaijutsu_kernel::repl::ReplSession>, OwnerInputGuard), WireAdmissionError> {
        let principal = self.connection.borrow().principal;
        let repl = self
            .kernel
            .kernel
            .repls()
            .get(repl_id)
            .ok_or_else(|| WireAdmissionError::Rpc(capnp::Error::failed(format!("repl {repl_id} not found"))))?;
        if repl.principal() != principal {
            return Err(WireAdmissionError::Rpc(capnp::Error::failed(format!(
                "repl {repl_id} belongs to another principal"
            ))));
        }
        let guard = self.admit_owner_input(repl.running_context(), FacadeReq::Shell).await?;
        if matches!(guard.shell_policy, Some(ShellPolicy::ReadOnly)) {
            return Err(WireAdmissionError::Refused(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::FacadeDenied,
                reason: "this context holds only shell_readonly; the persistent REPL is writable".into(),
                subject: "facade:shell".into(),
                ask: None,
                remedy: None,
            }));
        }
        Ok((repl, guard))
    }

    pub(crate) fn admit_repl_control(
        &self,
        repl_id: kaijutsu_kernel::repl::ReplId,
    ) -> Option<(Arc<kaijutsu_kernel::repl::ReplSession>, OwnerInputGuard)> {
        let principal = self.connection.borrow().principal;
        let repl = self.kernel.kernel.repls().get(repl_id)?;
        if repl.principal() != principal {
            return None;
        }
        let guard = self.admit_repl_owner(repl.running_context()).ok()?;
        Some((repl, guard))
    }

    /// T3 guard for `authorBlock` when authoring as `conn.principal`.
    /// Distinct from [`Self::admit_session_mirror`], which handles agent-session
    /// shaped mirror identities.
    pub(crate) fn admit_owner_block_author(
        &self,
        ctx: ContextId,
        author: PrincipalId,
    ) -> Result<BlockAuthorGuard, String> {
        let conn = self.connection.borrow();
        if author != conn.principal {
            return Err("authorBlock: principalId must be the connection's own principal".to_string());
        }
        console_assist_wire::gate_input(&conn, &self.kernel.kernel, ctx).map_err(|r| r.to_string())?;
        Ok(BlockAuthorGuard {
            kernel: self.kernel.clone(),
            ctx,
            author,
        })
    }

    /// Separate non-T3 path for hook mirrors and attached `driver/<ctx>` sidecars.
    pub(crate) fn admit_session_mirror(
        &self,
        ctx: ContextId,
        author: PrincipalId,
    ) -> Result<BlockAuthorGuard, String> {
        let conn = self.connection.borrow();
        console_assist_wire::gate_session_mirror(&conn, &self.kernel.kernel, ctx, author)
            .map_err(|r| r.to_string())?;
        Ok(BlockAuthorGuard {
            kernel: self.kernel.clone(),
            ctx,
            author,
        })
    }

    /// Admission for `declareContextMcpServers`. Host-side stdio MCP launches
    /// run on the server host, so only the verified `user` key of the person
    /// who owns `ctx` is admitted (`docs/rings.md`, "Out-of-kernel host exec").
    pub(crate) async fn admit_context_mcp_declare(
        &self,
        ctx: ContextId,
    ) -> Result<ContextMcpGuard, Result<String, capnp::Error>> {
        self.may_read_context(ctx).map_err(Err)?;
        let owner_key = {
            let conn = self.connection.borrow();
            console_assist_wire::gate_input(&conn, &self.kernel.kernel, ctx).is_ok()
        };
        if !owner_key {
            return Err(Ok(
                "declaring MCP servers starts programs on the server host, which takes the `user` key \
                 of the person who owns this context"
                    .to_string(),
            ));
        }
        Ok(ContextMcpGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            ctx,
        })
    }

    // --- T3b: console assist ---

    pub(crate) fn admit_console_owner(
        &self,
        console: ContextId,
    ) -> Result<ConsoleOwnerGuard, console_assist_wire::Refused> {
        let (owner, origin) = console_assist_wire::gate_console(&self.connection.borrow(), &self.kernel.kernel, console)?;
        Ok(ConsoleOwnerGuard {
            kernel: self.kernel.kernel.clone(),
            owner,
            origin,
            console,
        })
    }

    pub(crate) fn admit_console_proposal(
        &self,
        ask_id: &str,
    ) -> Result<ConsoleProposalGuard, console_assist_wire::Refused> {
        let origin = console_assist_wire::gate_proposal(&self.connection.borrow(), &self.kernel.kernel, ask_id)?;
        Ok(ConsoleProposalGuard {
            kernel: self.kernel.kernel.clone(),
            origin,
        })
    }

    // --- T4: ledger actor ---

    pub(crate) fn admit_ledger_actor(&self) -> LedgerActorGuard {
        let reader = self.reader();
        let principal = self.connection.borrow().principal;
        let user_key = reader.is_user_key();
        LedgerActorGuard {
            kernel: self.kernel.kernel.clone(),
            reader,
            principal,
            user_key,
        }
    }

    // --- T5: rig daemon identity ---

    pub(crate) fn admit_audio_node(&self, node: &str, rpc: &str) -> Result<AudioNodeGuard, capnp::Error> {
        let reader = self.reader();
        if !reader.is_audio_key() {
            return Err(capnp::Error::failed(format!(
                "{rpc}: requires a live audio key bound to this audio node"
            )));
        }
        let principal = self.connection.borrow().principal;
        require_audio_node_identity(&self.kernel.kernel_db, principal, node, rpc)
            .map_err(capnp::Error::failed)?;
        Ok(AudioNodeGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            principal,
        })
    }

    /// T5: a live `KeyRole::Audio` key of a live `audio/<host>` character.
    pub(crate) fn admit_rig(&self, rpc: &str) -> Result<AudioNodeGuard, capnp::Error> {
        let reader = self.reader();
        let principal = self.connection.borrow().principal;
        let authorized = is_live_rig(&reader, &self.kernel.kernel_db, principal);
        if !authorized {
            return Err(capnp::Error::failed(format!(
                "{rpc}: requires the audio key of a live audio/<host> character"
            )));
        }
        Ok(AudioNodeGuard {
            kernel: self.kernel.clone(),
            connection: self.connection.clone(),
            principal,
        })
    }

    pub(crate) async fn open_audio_cas(&self, raw_hash: &str) -> Result<AudioCasReadGuard, VfsErrorKind> {
        let rig = self.admit_rig("openCas").map_err(|_| VfsErrorKind::PermissionDenied)?;
        if raw_hash.len() != 32 || !raw_hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(VfsErrorKind::InvalidPath);
        }
        rig.kernel.kernel_db.lock().cas_read_allowed(&rig.audio_cas_read(raw_hash))
            .map_err(|stop| match stop {
                kaijutsu_kernel::kernel_db::CasReadStop::NotFound(_) => VfsErrorKind::NotFound,
                kaijutsu_kernel::kernel_db::CasReadStop::Refused(_) => VfsErrorKind::PermissionDenied,
                kaijutsu_kernel::kernel_db::CasReadStop::Unrecorded(_) => VfsErrorKind::Io,
            })?;

        let cas = kaijutsu_kernel::vfs::CasFs::new(rig.kernel.kernel.cas().clone());
        let path = std::path::Path::new(&raw_hash[..2]).join(raw_hash);
        let stat_path = path.clone();
        let size = audio_cas_io(move || {
            futures::executor::block_on(cas.getattr(&stat_path))
                .map(|attr| attr.size)
                .map_err(|e| e.kind())
        }).await?;
        let reader = AudioCasReadGuard { rig, hash: raw_hash.to_owned(), path, size };
        reader.require_current_grant()?;
        Ok(reader)
    }

    /// Return a `VfsImpl` bound to a live `ConfigReach` closure so demotions
    /// and `config-writes.toml` edits take effect on open handles (#21).
    pub(crate) fn open_vfs(&self) -> crate::rpc::VfsImpl {
        let conn = self.connection.borrow();
        let session = Some((conn.session_id, conn.session_contexts.clone()));
        let reader = Reader::of(&conn);
        let reader_for_owner = reader.clone();
        let weak = Arc::downgrade(&self.kernel.kernel);
        let config_reach: kaijutsu_kernel::vfs::ConfigReach = Arc::new(move || match weak.upgrade() {
            Some(kernel) => reader.config_writes(&kernel),
            None => kaijutsu_kernel::vfs::ConfigWrites::Unusable {
                name: "this connection".to_string(),
                reason: "the kernel is shutting down".to_string(),
            },
        });
        crate::rpc::VfsImpl::with_owner_key_check(
            self.kernel.kernel.clone(),
            conn.principal,
            session,
            config_reach,
            Arc::new(move || reader_for_owner.is_user_key()),
        )
    }

    pub(crate) fn client_view_key(&self, client_id: &str) -> String {
        format!("{}:{client_id}", self.connection.borrow().principal.to_hex())
    }
}

pub(crate) enum KjAdmission {
    Help,
    Execute(ContextActGuard),
}

// --- Guard types ---

/// T0 guard: liveness and principal-scoped metadata only.
pub(crate) struct LivenessGuard<'a> {
    gate: &'a RpcGate,
}

impl LivenessGuard<'_> {
    pub(crate) fn kernel_id(&self) -> kaijutsu_types::KernelId {
        self.gate.kernel.id
    }

    pub(crate) fn principal(&self) -> PrincipalId {
        self.gate.connection.borrow().principal
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.gate.connection.borrow().session_id
    }

    pub(crate) fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.gate.connection.borrow().cancel_token()
    }

    pub(crate) fn disconnect_token(&self) -> DisconnectToken {
        self.gate.connection.borrow().disconnect_token()
    }

    pub(crate) fn client_view_key(&self, client_id: &str) -> String {
        self.gate.client_view_key(client_id)
    }

    pub(crate) fn set_client_view(&self, client_id: &str, ctx: ContextId) -> Result<(), capnp::Error> {
        let key = self.client_view_key(client_id);
        self.gate
            .kernel
            .kernel_db
            .lock()
            .set_client_view(&key, ctx)
            .map_err(|e| capnp::Error::failed(format!("failed to persist client view: {e}")))
    }

    pub(crate) fn get_client_view(&self, client_id: &str) -> Result<Option<ContextId>, capnp::Error> {
        let key = self.client_view_key(client_id);
        self.gate
            .kernel
            .kernel_db
            .lock()
            .get_client_view(&key)
            .map_err(|e| capnp::Error::failed(format!("failed to read client view: {e}")))
    }

    pub(crate) fn registers_put(&self, writes: &[kaijutsu_types::editor::RegisterWrite]) -> Result<(), capnp::Error> {
        let (principal, origin) = (self.principal(), self.session_id());
        self.gate
            .kernel
            .kernel
            .registers_put(principal, Some(origin), writes)
            .map_err(|e| capnp::Error::failed(format!("registers_put failed: {e}")))
    }

    pub(crate) fn registers_get(&self) -> Result<Vec<kaijutsu_types::editor::RegisterText>, capnp::Error> {
        self.gate
            .kernel
            .kernel
            .registers_get(self.principal())
            .map_err(|e| capnp::Error::failed(format!("registers_get failed: {e}")))
    }

    pub(crate) fn subscribe_editor_events(&self) -> kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::flows::EditorFlow> {
        self.gate.kernel.kernel.editor_flows().subscribe("editor.*")
    }

    pub(crate) async fn attach_peer(
        &self,
        nick: String,
        instance: String,
        detach_key: String,
    ) -> Result<kaijutsu_kernel::PeerInfo, capnp::Error> {
        let kernel_arc = self.gate.kernel.kernel.clone();
        let config = kaijutsu_kernel::PeerConfig {
            nick,
            instance,
            principal: Some(self.principal()),
        };
        let info = kernel_arc
            .attach_peer(config)
            .await
            .map_err(|e| capnp::Error::failed(format!("attachPeer: {e}")))?;
        self.gate.connection.borrow_mut().record_peer_attachment(kernel_arc, detach_key, info.attach_id);
        Ok(info)
    }

    pub(crate) async fn list_peers(&self) -> Vec<kaijutsu_kernel::PeerInfo> {
        self.gate.kernel.kernel.list_peers().await
    }

    pub(crate) async fn detach_peer(&self, nick: &str) -> Result<(), capnp::Error> {
        self.gate
            .kernel
            .kernel
            .detach_peer(nick, self.principal())
            .await
            .map(|_| ())
            .map_err(|e| capnp::Error::failed(format!("detachPeer: {e}")))
    }
}

/// T1 guard: global reads with live private-context filtering and held-drift concealment.
pub(crate) struct GlobalReadGuard<'a> {
    gate: &'a RpcGate,
}

/// Narrow stream handle returned by [`GlobalReadGuard::subscribe_turn_stream`].
pub(crate) struct TurnStream {
    pub(crate) events: kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::flows::TurnFlow>,
    pub(crate) kernel_id: kaijutsu_types::KernelId,
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) reader: Reader,
    pub(crate) conn_cancel: tokio_util::sync::CancellationToken,
    pub(crate) disconnect: DisconnectToken,
}

/// Narrow stream handle returned by [`GlobalReadGuard::subscribe_ledger_stream`].
pub(crate) struct LedgerStream {
    pub(crate) sub: kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::flows::LedgerFlow>,
    pub(crate) kernel_id: kaijutsu_types::KernelId,
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    pub(crate) reader: Reader,
    pub(crate) conn_cancel: tokio_util::sync::CancellationToken,
    pub(crate) disconnect: DisconnectToken,
}

/// Narrow stream handle returned by [`GlobalReadGuard::subscribe_block_stream`].
pub(crate) struct BlockStream {
    pub(crate) block_sub: kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::flows::BlockFlow>,
    pub(crate) kernel_id: kaijutsu_types::KernelId,
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) reader: Reader,
    pub(crate) conn_cancel: tokio_util::sync::CancellationToken,
    pub(crate) disconnect: DisconnectToken,
    pub(crate) subscription_registry: Arc<parking_lot::Mutex<std::collections::HashMap<crate::rpc::SubscriptionKey, crate::rpc::SubscriptionEntry>>>,
}

/// Narrow read-only handles returned by [`GlobalReadGuard::list_contexts_deps`].
pub(crate) struct ListContextsDeps {
    pub(crate) person: Option<PrincipalId>,
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    pub(crate) semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
    pub(crate) documents: kaijutsu_kernel::SharedBlockStore,
}

impl GlobalReadGuard<'_> {
    pub(crate) fn subscribe_turn_stream(&self) -> TurnStream {
        TurnStream {
            events: self.gate.kernel.kernel.turn_flows().subscribe("turn.*"),
            kernel_id: self.gate.kernel.id,
            kernel: self.gate.kernel.kernel.clone(),
            reader: self.gate.reader(),
            conn_cancel: self.cancel_token(),
            disconnect: self.disconnect_token(),
        }
    }

    pub(crate) fn subscribe_ledger_stream(&self) -> LedgerStream {
        LedgerStream {
            sub: self.gate.kernel.kernel.ledger_flows().subscribe("ledger.changed"),
            kernel_id: self.gate.kernel.id,
            kernel: self.gate.kernel.kernel.clone(),
            kernel_db: self.gate.kernel.kernel_db.clone(),
            reader: self.gate.reader(),
            conn_cancel: self.cancel_token(),
            disconnect: self.disconnect_token(),
        }
    }

    pub(crate) fn subscribe_block_stream(&self, pattern: &str) -> BlockStream {
        BlockStream {
            block_sub: self.gate.kernel.kernel.block_flows().subscribe(pattern),
            kernel_id: self.gate.kernel.id,
            kernel: self.gate.kernel.kernel.clone(),
            reader: self.gate.reader(),
            conn_cancel: self.cancel_token(),
            disconnect: self.disconnect_token(),
            subscription_registry: self.gate.kernel.subscription_registry.clone(),
        }
    }

    pub(crate) fn list_contexts_deps(&self) -> ListContextsDeps {
        ListContextsDeps {
            person: self.reader().is_user_key().then(|| self.gate.connection.borrow().principal),
            kernel: self.gate.kernel.kernel.clone(),
            kernel_db: self.gate.kernel.kernel_db.clone(),
            semantic_index: self.gate.kernel.kj_dispatcher.semantic_index(),
            documents: self.gate.kernel.documents.clone(),
        }
    }

    pub(crate) async fn read_config(&self, canonical: &str) -> Result<Vec<u8>, kaijutsu_kernel::VfsError> {
        use kaijutsu_kernel::VfsOps;
        self.gate.kernel.kernel.vfs().read_all(std::path::Path::new(canonical)).await
    }

    pub(crate) async fn list_tracks_snapshot(&self) -> capnp::Result<Vec<kaijutsu_kernel::hyoushigi::TrackSnapshot>> {
        match self.gate.kernel.kernel.request_track_snapshot() {
            Ok(rx) => rx.await.map_err(|_| {
                capnp::Error::failed("beat scheduler dropped track snapshot reply".into())
            }),
            Err(kaijutsu_kernel::hyoushigi::BeatSendError::NotWired) => Ok(Vec::new()),
            Err(err) => Err(capnp::Error::failed(format!("beat scheduler unavailable: {err}"))),
        }
    }

    pub(crate) fn reader(&self) -> Reader {
        self.gate.reader()
    }

    pub(crate) fn principal(&self) -> PrincipalId {
        self.gate.connection.borrow().principal
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.gate.connection.borrow().session_id
    }

    pub(crate) fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.gate.connection.borrow().cancel_token()
    }

    pub(crate) fn disconnect_token(&self) -> DisconnectToken {
        self.gate.connection.borrow().disconnect_token()
    }

    pub(crate) async fn help_kj(&self, argv: &[String]) -> Result<ExecutedKj, capnp::Error> {
        kaijutsu_kernel::runtime::structured::help_kj(&self.gate.kernel.kernel, argv)
            .await
            .map_err(capnp::Error::failed)
    }

    pub(crate) fn hidden_contexts(&self) -> Result<HashSet<ContextId>, capnp::Error> {
        self.reader()
            .hidden_contexts(&self.gate.kernel.kernel)
            .map_err(|_| capnp::Error::failed("list_contexts: private contexts unreadable".into()))
    }

    pub(crate) fn conceal_asks(&self, asks: &mut [kaijutsu_types::AskSummary]) {
        self.reader().conceal_asks(&self.gate.kernel.kernel, asks);
    }

    /// Return only staged drifts whose target is readable and owned, performed,
    /// or staged by this connection (#10), paired with whether the drift's
    /// origin context ID may be shown to this connection.
    /// Drops the `drift` lock before checking `auth.db`/`kernel_db` to preserve
    /// the `kernel_db -> drift` lock order.
    pub(crate) fn visible_drift_queue(&self) -> Vec<(StagedDrift, bool)> {
        let snapshot = self.gate.kernel.kernel.drift().read().queue().to_vec();
        let reader = self.reader();
        snapshot
            .into_iter()
            .filter(|item| self.gate.principal_owns_or_performs_drift(item))
            .map(|item| {
                let origin_visible = item
                    .origin
                    .as_context()
                    .is_none_or(|src| reader.may_read(&self.gate.kernel.kernel, src).is_ok());
                (item, origin_visible)
            })
            .collect()
    }

    pub(crate) fn register_block_subscription(
        &self,
        instance: String,
        handle: tokio::task::AbortHandle,
        generation: u64,
    ) -> (
        Arc<parking_lot::Mutex<std::collections::HashMap<crate::rpc::SubscriptionKey, crate::rpc::SubscriptionEntry>>>,
        crate::rpc::SubscriptionKey,
        crate::rpc::SubscriptionRegistration,
    ) {
        let registry = self.gate.kernel.subscription_registry.clone();
        let key = (crate::rpc::SubscriptionKind::Block, self.principal(), instance);
        let outcome = crate::rpc::register_subscription(
            &registry,
            key.clone(),
            self.session_id(),
            handle,
            generation,
        );
        (registry, key, outcome)
    }

    pub(crate) fn list_asks(
        &self,
        filter: &kaijutsu_types::AskFilter,
    ) -> Result<kaijutsu_kernel::ledger_view::AskListing, capnp::Error> {
        let mut listing = kaijutsu_kernel::ledger_view::list_asks(&self.gate.kernel.kernel_db.lock(), filter)
            .map_err(|e| capnp::Error::failed(format!("listAsks: {e}")))?;
        self.conceal_asks(&mut listing.asks);
        Ok(listing)
    }

    pub(crate) fn get_ask(&self, request_id: &str) -> Result<Option<kaijutsu_types::AskDetail>, capnp::Error> {
        let mut detail = kaijutsu_kernel::ledger_view::get_ask(&self.gate.kernel.kernel_db.lock(), request_id)
            .map_err(|e| capnp::Error::failed(format!("getAsk: {e}")))?;
        if let Some(d) = &mut detail {
            self.reader().conceal_ask_detail(&self.gate.kernel.kernel, d);
        }
        Ok(detail)
    }

    pub(crate) fn resolve_context_label_row(
        &self,
        label: &str,
    ) -> Result<Option<(ContextRow, Option<String>, kaijutsu_kernel::ContextModelLookup, kaijutsu_kernel::kernel_db::ContextFacts)>, capnp::Error> {
        let context_id = {
            let db = self.gate.kernel.kernel_db.lock();
            db.find_context_by_label(label)
                .map_err(|e| capnp::Error::failed(format!("resolve_context_label: KernelDb lookup for '{label}' failed: {e}")))?
                .map(|row| row.context_id)
        };
        let Some(context_id) = context_id else {
            return Ok(None);
        };
        // Check visibility without holding `kernel_db`, since `may_read` locks it.
        if self.reader().may_read(&self.gate.kernel.kernel, context_id).is_err() {
            return Ok(None);
        }
        let db = self.gate.kernel.kernel_db.lock();
        let Some(row) = db.get_context(context_id).map_err(|e| {
            capnp::Error::failed(format!("resolve_context_label: KernelDb lookup for '{label}' failed: {e}"))
        })? else {
            return Ok(None);
        };
        let cwd = db.get_context_shell(row.context_id).ok().flatten().and_then(|shell| shell.cwd);
        let bound = kaijutsu_kernel::context_model(&db, row.context_id).map_err(|e| {
            capnp::Error::failed(format!("resolve_context_label: model binding of '{label}' unreadable: {e}"))
        })?;
        let facts = db.context_facts(row.context_id).map_err(|e| {
            capnp::Error::failed(format!("resolve_context_label: facts of '{label}' unreadable: {e}"))
        })?;
        Ok(Some((row, cwd, bound, facts)))
    }
}

/// T1 guard: single-context reads after `Reader::may_read` passes.
pub(crate) struct ContextReadGuard<'a> {
    gate: &'a RpcGate,
    ctx: ContextId,
}

impl ContextReadGuard<'_> {
    pub(crate) fn context_id(&self) -> ContextId {
        self.ctx
    }

    /// Pull streaming block text tails for this admitted context without
    /// bypassing `RpcGate`. Callers should re-admit via `admit_context_read`
    /// and call [`Self::redact_text_slices`] after awaiting `waitMs`.
    pub(crate) async fn read_text_wait(
        &self,
        requests: &[kaijutsu_types::TextReadRequest],
        wait_ms: u64,
    ) -> Result<kaijutsu_types::TextReadResponse, capnp::Error> {
        self.gate
            .kernel
            .kernel
            .blocks()
            .read_text_wait(self.ctx, requests, wait_ms)
            .await
            .map_err(|e| capnp::Error::failed(format!("read_text: {e}")))
    }

    /// Redact any held or isolated console drift the caller may not read.
    /// Fails closed if block inspection fails, returns `gen = 0`, marks
    /// `finished = true` and `last_delta_age_ms = 0`, and recomputes
    /// `next_poll_ms` so held-drift open state and delta timing are never leaked.
    pub(crate) fn redact_text_slices(
        &self,
        response: &mut kaijutsu_types::TextReadResponse,
    ) {
        let kernel = &self.gate.kernel.kernel;
        let read_as = self.reader().read_as();
        let mut any_redacted = false;
        for slice in &mut response.slices {
            if !slice.missing {
                let redact = match kernel.blocks().get_block_snapshot(self.ctx, &slice.block_id) {
                    Ok(Some(snap)) => {
                        kaijutsu_kernel::runtime::console_assist::is_held_candidate(&snap)
                            && !kernel.may_read_held(self.ctx, &snap, &read_as)
                    }
                    Ok(None) => false,
                    Err(_) => true,
                };
                if redact {
                    any_redacted = true;
                    let placeholder = kaijutsu_kernel::runtime::console_assist::HELD_PLACEHOLDER;
                    slice.generation = 0;
                    slice.is_append = false;
                    slice.offset = 0;
                    slice.len = placeholder.chars().count() as u64;
                    slice.text = placeholder.to_string();
                    slice.finished = true;
                    slice.rate = 0.0;
                    slice.last_delta_age_ms = 0;
                }
            }
        }
        if any_redacted {
            let mut any_open = false;
            let mut min_age_ms = u64::MAX;
            let mut max_rate = 0.0f32;
            for s in &response.slices {
                if !s.finished && !s.missing {
                    any_open = true;
                    min_age_ms = min_age_ms.min(s.last_delta_age_ms);
                    if s.rate > max_rate {
                        max_rate = s.rate;
                    }
                }
            }
            response.next_poll_ms = if !any_open {
                0
            } else if min_age_ms < 200 || max_rate > 20.0 {
                50
            } else if min_age_ms < 1_000 {
                150
            } else {
                400
            };
        }
    }

    pub(crate) async fn ensure_joinable(&self) -> Result<(kaijutsu_types::KernelId, [u8; 16]), capnp::Error> {
        let trace_id = crate::rpc::ensure_context_joinable(&self.gate.kernel, self.ctx).await?;
        Ok((self.gate.kernel.id, trace_id))
    }

    pub(crate) fn reader(&self) -> Reader {
        self.gate.reader()
    }

    pub(crate) fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.gate.connection.borrow().cancel_token()
    }

    pub(crate) fn disconnect_token(&self) -> DisconnectToken {
        self.gate.connection.borrow().disconnect_token()
    }

    pub(crate) fn get_blocks(
        &self,
        query: &kaijutsu_types::BlockQuery,
    ) -> Result<(Vec<kaijutsu_types::BlockSnapshot>, u64), capnp::Error> {
        let (mut blocks, version) = self
            .gate
            .kernel
            .documents
            .query_versioned(self.ctx, query)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        self.reader().conceal_blocks(&self.gate.kernel.kernel, self.ctx, &mut blocks);
        Ok((blocks, version))
    }

    pub(crate) fn version(&self) -> Result<u64, capnp::Error> {
        self.gate
            .kernel
            .documents
            .version(self.ctx)
            .map_err(|e| capnp::Error::failed(e.to_string()))
    }

    pub(crate) fn turn_in_flight(&self) -> bool {
        self.gate.kernel.kernel.turn_in_flight(self.ctx)
    }

    pub(crate) fn input_state(&self) -> Result<(String, u64), capnp::Error> {
        let principal = self.gate.connection.borrow().principal;
        let documents = &self.gate.kernel.documents;
        let draft = documents
            .draft_block(self.ctx, principal)
            .map_err(|e| capnp::Error::failed(format!("get_input_state failed: {e}")))?;
        let content = draft.map(|d| d.content).unwrap_or_default();
        let version = documents.version(self.ctx).unwrap_or(0);
        Ok((content, version))
    }

    pub(crate) fn cwd(&self) -> Result<Option<std::path::PathBuf>, capnp::Error> {
        crate::rpc::require_context_exists(&self.gate.kernel, self.ctx)?;
        kaijutsu_kernel::runtime::shell_state::context_cwd(&self.gate.kernel.kernel, self.ctx)
            .map_err(capnp::Error::failed)
    }

    pub(crate) fn label(&self) -> String {
        self.gate
            .kernel
            .kernel
            .drift()
            .read()
            .get(self.ctx)
            .and_then(|h| h.label.clone())
            .unwrap_or_default()
    }

    pub(crate) fn bind_joined_context(&self) {
        let conn = self.gate.connection.borrow();
        conn.session_contexts.insert(conn.session_id, self.ctx);
    }

    pub(crate) fn binding_allows_fork(&self) -> Result<bool, capnp::Error> {
        crate::rpc::require_context_exists(&self.gate.kernel, self.ctx)?;
        if !self.gate.kernel.documents.ensure_loaded(self.ctx).map_err(|e| capnp::Error::failed(e.to_string()))? {
            return Err(capnp::Error::failed(format!("context {} is not materialized", self.ctx)));
        }
        let binding = self
            .gate
            .kernel
            .kernel_db
            .lock()
            .get_context_binding(self.ctx)
            .map_err(|e| capnp::Error::failed(format!("failed to read context binding: {e}")))?
            .unwrap_or_default();
        Ok(binding.allows(&Capability::Fork))
    }

    pub(crate) fn start_feed(&self, observer: crate::ui_capnp::context_observer::Client) {
        let block_flows = self.gate.kernel.kernel.block_flows().clone();
        let kernel_id = self.gate.kernel.id;
        let conn_cancel = self.cancel_token();
        let disconnect = self.disconnect_token();
        let reader = self.reader();
        let conceal_reader = reader.clone();
        let kernel = self.gate.kernel.kernel.clone();
        let conceal_kernel = kernel.clone();
        let ctx = self.ctx;
        tokio::task::spawn_local(crate::context_feed::start_context_feed(
            observer,
            ctx,
            &block_flows,
            kernel_id,
            conn_cancel,
            disconnect,
            Box::new(move || reader.may_read(&kernel, ctx).is_ok()),
            Box::new(move |flow| conceal_reader.concealed_flow(&conceal_kernel, flow)),
        ));
    }
}

/// T2 guard: authorized context action (and optional checked `ShellPolicy`).
pub(crate) struct ContextActGuard {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
    ctx: ContextId,
    principal: PrincipalId,
    session_id: SessionId,
    shell_policy: Option<ShellPolicy>,
}

impl ContextActGuard {
    pub(crate) async fn list_tool_defs(
        self,
    ) -> Result<Vec<(String, serde_json::Value, Option<String>)>, capnp::Error> {
        self.kernel
            .kernel
            .list_tool_defs_via_broker(self.ctx, self.principal)
            .await
            .map_err(|e| {
                log::error!(
                    "get_tool_schemas: list_tool_defs_via_broker failed for context {}: {e}",
                    self.ctx
                );
                capnp::Error::failed(format!("list_tool_defs_via_broker: {e}"))
            })
    }

    pub(crate) async fn execute_shell_with_causal(
        self,
        code: String,
        user_initiated: bool,
        causal: Option<kaijutsu_kernel::invocation::PeerCausalClaim>,
    ) -> Result<kaijutsu_kernel::runtime::interactive::ShellSubmission, capnp::Error> {
        let policy = self
            .shell_policy
            .ok_or_else(|| capnp::Error::failed("execute_shell: missing shell facade admission".into()))?;
        crate::rpc::execute_shell_command_with_causal(
            ShellSource::Code(code),
            self.ctx,
            self.principal,
            policy,
            user_initiated,
            causal,
            &self.kernel,
            &self.connection,
        )
        .await
    }

    pub(crate) async fn execute_kj(
        self,
        argv: &[String],
        quiet: bool,
    ) -> Result<Result<ExecutedKj, kaijutsu_types::Refusal>, capnp::Error> {
        let reviewer = crate::rpc::context_reviewer_for(&self.kernel, self.ctx, self.principal).await;
        let identity = kaijutsu_kernel::runtime::context_shell::ShellIdentity {
            requester: self.principal,
            performer: self.principal,
            reviewer,
            context: self.ctx,
            session: self.session_id,
        };
        kaijutsu_kernel::runtime::structured::execute_kj(&self.kernel.kernel, identity, argv, quiet)
            .await
            .map_err(capnp::Error::failed)
    }

    pub(crate) fn complete_block(
        self,
        block_id: &BlockId,
        status: kaijutsu_types::Status,
        exit_code: Option<i32>,
    ) -> Result<(), String> {
        let store = &self.kernel.documents;
        if let Some(code) = exit_code {
            store
                .set_exit_code(self.ctx, block_id, Some(code))
                .map_err(|e| format!("set_exit_code failed: {e}"))?;
        }
        store
            .set_status_by(self.ctx, block_id, status, Some(self.principal))
            .map_err(|e| e.to_string())
    }

    pub(crate) fn set_block_excluded(self, block_id: &BlockId, excluded: bool) -> Result<u64, capnp::Error> {
        self.kernel
            .kernel
            .drift()
            .read()
            .require_curatable(self.ctx)
            .map_err(capnp::Error::failed)?;
        self.kernel
            .documents
            .set_excluded_by(self.ctx, block_id, excluded, self.principal)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        self.kernel
            .documents
            .version(self.ctx)
            .map_err(|e| capnp::Error::failed(e.to_string()))
    }

    pub(crate) fn move_block(self, block_id: &BlockId, after: Option<&BlockId>) -> Result<u64, capnp::Error> {
        self.kernel
            .kernel
            .drift()
            .read()
            .require_curatable(self.ctx)
            .map_err(capnp::Error::failed)?;
        self.kernel
            .documents
            .move_block(self.ctx, block_id, after)
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        self.kernel
            .documents
            .version(self.ctx)
            .map_err(|e| capnp::Error::failed(e.to_string()))
    }

    pub(crate) async fn set_cwd(self, path: &str) -> Result<Result<(), String>, capnp::Error> {
        crate::rpc::set_context_cwd(&self.kernel, &self.connection, self.ctx, path).await
    }

    pub(crate) fn interrupt(self, immediate: bool) -> Result<bool, capnp::Error> {
        let outcome = self
            .kernel
            .kernel
            .interrupt_context(self.ctx, immediate, self.principal)
            .map_err(|error| capnp::Error::failed(format!("interruptContext: could not record the interrupt: {error}")))?;
        let success = outcome.turn_interrupted || outcome.continuation_closed;
        log::info!(
            "interruptContext: context={}, immediate={}, turn_interrupted={}, continuation_closed={}, success={}",
            self.ctx, immediate, outcome.turn_interrupted, outcome.continuation_closed, success
        );
        Ok(success)
    }

    pub(crate) async fn commit_capture(self, mime: &str, cas_hash: &str, payload: Vec<u8>) -> Result<BlockId, capnp::Error> {
        if !cas_hash.is_empty() {
            return Err(capnp::Error::failed(
                "commitCapture: CAS payloads are not built yet — send the batch inline".into(),
            ));
        }
        if mime != kaijutsu_audio::MIDI_CAPTURE_MIME {
            return Err(capnp::Error::failed(format!(
                "commitCapture: unsupported mime {mime} (this build accepts {})",
                kaijutsu_audio::MIDI_CAPTURE_MIME
            )));
        }
        let rx = self
            .kernel
            .kernel
            .send_capture_commit(self.ctx, payload, self.principal)
            .map_err(|e| match e {
                kaijutsu_kernel::hyoushigi::BeatSendError::NotWired => {
                    capnp::Error::failed("no beat scheduler is running".into())
                }
                kaijutsu_kernel::hyoushigi::BeatSendError::Full => {
                    capnp::Error::failed("beat scheduler ingress queue is full".into())
                }
                kaijutsu_kernel::hyoushigi::BeatSendError::Closed => {
                    capnp::Error::failed("beat scheduler is closed".into())
                }
            })?;
        rx.await
            .map_err(|_| capnp::Error::failed("beat scheduler dropped the capture commit".into()))?
            .map_err(capnp::Error::failed)
    }

    pub(crate) fn skill_call_context(&self) -> Result<CallContext, capnp::Error> {
        if self.principal == PrincipalId::system() {
            return Err(capnp::Error::failed("skills require an authenticated principal".into()));
        }
        let loaded = self
            .kernel
            .documents
            .ensure_loaded(self.ctx)
            .map_err(|e| capnp::Error::failed(format!("skills: failed to load context {}: {e}", self.ctx.short())))?;
        if !loaded {
            return Err(capnp::Error::failed(format!(
                "skills require an active context: {} is not materialized",
                self.ctx.short()
            )));
        }
        let archived = self
            .kernel
            .kernel_db
            .lock()
            .get_context(self.ctx)
            .map_err(|e| capnp::Error::failed(format!("skills: context authority unavailable: {e}")))?
            .ok_or_else(|| capnp::Error::failed("skills: context not found".into()))?
            .is_archived();
        if archived {
            return Err(capnp::Error::failed(format!("skills: context {} is archived", self.ctx.short())));
        }
        Ok(CallContext::new(self.principal, self.ctx, self.session_id, self.kernel.id))
    }

    pub(crate) async fn list_skills(self) -> Result<Vec<kaijutsu_kernel::skills::SkillMetadata>, capnp::Error> {
        let call = self.skill_call_context()?;
        self.kernel
            .kernel
            .list_skills(&call)
            .await
            .map_err(|e| capnp::Error::failed(format!("list_skills: {e}")))
    }

    pub(crate) async fn read_skill(self, name_or_uri: &str) -> Result<String, capnp::Error> {
        let call = self.skill_call_context()?;
        self.kernel
            .kernel
            .read_skill(&call, name_or_uri)
            .await
            .map_err(|e| capnp::Error::failed(format!("read_skill: {e}")))
    }
}

/// T2 guard for `driftCancel` checking the target row before cancellation.
pub(crate) struct DriftCancelGuard<'a> {
    gate: &'a RpcGate,
    staged_id: u64,
}

impl DriftCancelGuard<'_> {
    pub(crate) fn cancel_if_authorized(self) -> bool {
        // Snapshot and drop the `drift` lock before `principal_owns_or_performs_drift`
        // acquires `kernel_db`, preserving the `kernel_db -> drift` lock order.
        let snapshot = self
            .gate
            .kernel
            .kernel
            .drift()
            .read()
            .queue()
            .iter()
            .find(|s| s.id == self.staged_id)
            .cloned();
        let Some(item) = snapshot else {
            return false;
        };
        if !self.gate.principal_owns_or_performs_drift(&item) {
            return false;
        }
        let mut drift = self.gate.kernel.kernel.drift().write();
        let still_same = drift
            .queue()
            .iter()
            .find(|s| s.id == self.staged_id)
            .is_some_and(|s| s.target_ctx == item.target_ctx && s.staged_by == item.staged_by);
        if !still_same {
            return false;
        }
        drift.cancel(self.staged_id)
    }
}

/// T2 guard for editor operations (exposes only editor actions, no `&Kernel`).
pub(crate) struct EditorGuard {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
}

impl EditorGuard {
    pub(crate) fn actor(&self) -> PrincipalId {
        self.connection.borrow().principal
    }

    pub(crate) fn config_reach(&self) -> kaijutsu_kernel::editor::ConfigReach {
        let reader = Reader::of(&self.connection.borrow());
        let weak = Arc::downgrade(&self.kernel.kernel);
        Arc::new(move || match weak.upgrade() {
            Some(kernel) => reader.config_writes(&kernel),
            None => kaijutsu_kernel::vfs::ConfigWrites::Unusable {
                name: "this connection".to_string(),
                reason: "the kernel is shutting down".to_string(),
            },
        })
    }

    pub(crate) async fn open(
        self,
        path: &str,
    ) -> Result<(kaijutsu_kernel::editor::EditorSessionId, kaijutsu_kernel::editor::EditorState), capnp::Error> {
        let owner = self.actor();
        if let Some(hash) = kaijutsu_kernel::vfs::cas_object_at(std::path::Path::new(path)) {
            let hash_str = hash.to_string();
            let (active_ctx, owner_user_key) = {
                let conn = self.connection.borrow();
                (conn.require_context().ok(), Reader::of(&conn).is_user_key())
            };
            let read = kaijutsu_kernel::kernel_db::CasRead {
                requester: owner,
                performer: owner,
                context: active_ctx,
                hash: Some(&hash_str),
                route: kaijutsu_kernel::kernel_db::CasReadRoute::RpcVfs,
                owner_user_key,
            };
            if let Err(stop) = self.kernel.kernel_db.lock().cas_read_allowed(&read) {
                return Err(capnp::Error::failed(format!("editor_open failed: {path}: {stop}")));
            }
        }
        let config_writes = self.config_reach();
        let (id, state) = self
            .kernel
            .kernel
            .editor_open_owned(path, owner)
            .await
            .map_err(|e| capnp::Error::failed(format!("editor_open failed: {e}")))?;
        if let Err(e) = self.kernel.kernel.editor_set_config_writes(id, config_writes) {
            let _ = self.kernel.kernel.editor_close(id, owner).await;
            return Err(capnp::Error::failed(format!("editor_open failed: {e}")));
        }
        Ok((id, state))
    }

    pub(crate) async fn keys(
        self,
        id: kaijutsu_kernel::editor::EditorSessionId,
        keys: &str,
    ) -> Result<kaijutsu_kernel::kernel::EditorKeysReply, capnp::Error> {
        let (actor, reader, active_ctx) = {
            let conn = self.connection.borrow();
            (conn.principal, Reader::of(&conn), conn.require_context().ok())
        };
        let cap_refusal = crate::rpc::editor_capability_refusal(&self.kernel.kernel, &reader, active_ctx).await;
        let can_write = cap_refusal.is_none();
        self.kernel
            .kernel
            .editor_keys_guarded(id, keys, actor, can_write, cap_refusal.as_deref())
            .await
            .map_err(|e| capnp::Error::failed(format!("editor_keys failed: {e}")))
    }

    pub(crate) async fn insert(
        self,
        id: kaijutsu_kernel::editor::EditorSessionId,
        text: &str,
    ) -> Result<kaijutsu_kernel::editor::EditorState, capnp::Error> {
        let (actor, reader, active_ctx) = {
            let conn = self.connection.borrow();
            (conn.principal, Reader::of(&conn), conn.require_context().ok())
        };
        let cap_refusal = crate::rpc::editor_capability_refusal(&self.kernel.kernel, &reader, active_ctx).await;
        self.kernel
            .kernel
            .editor_insert_guarded(id, text, actor, cap_refusal.as_deref())
            .await
            .map_err(|e| capnp::Error::failed(format!("editor_insert failed: {e}")))
    }

    pub(crate) fn state(
        self,
        id: kaijutsu_kernel::editor::EditorSessionId,
    ) -> Result<kaijutsu_kernel::editor::EditorState, capnp::Error> {
        let actor = self.actor();
        self.kernel
            .kernel
            .editor_state_for(id, actor)
            .map_err(|e| capnp::Error::failed(format!("editor_state failed: {e}")))
    }

    pub(crate) async fn save(
        self,
        id: kaijutsu_kernel::editor::EditorSessionId,
    ) -> Result<kaijutsu_kernel::editor::EditorState, capnp::Error> {
        let (actor, reader, active_ctx) = {
            let conn = self.connection.borrow();
            (conn.principal, Reader::of(&conn), conn.require_context().ok())
        };
        self.kernel
            .kernel
            .require_editor_opener(id, actor)
            .map_err(|e| capnp::Error::failed(format!("editor_save failed: {e}")))?;
        if let Some(reason) =
            crate::rpc::editor_capability_refusal(&self.kernel.kernel, &reader, active_ctx).await
        {
            if let Ok(state) = self.kernel.kernel.editor_state_for(id, actor)
                && let Err(cfg_err) = self
                    .config_reach()()
                    .check(
                        self.kernel.kernel.vfs(),
                        std::path::Path::new(&state.path),
                        kaijutsu_kernel::vfs::Reach::Follow,
                    )
                    .await
            {
                return Err(capnp::Error::failed(format!("editor_save failed: {cfg_err}")));
            }
            return Err(capnp::Error::failed(format!("editor_save failed: {reason}")));
        }
        self.kernel
            .kernel
            .editor_save(id)
            .await
            .map_err(|e| capnp::Error::failed(format!("editor_save failed: {e}")))
    }

    pub(crate) async fn quit(
        self,
        id: kaijutsu_kernel::editor::EditorSessionId,
    ) -> Result<(), capnp::Error> {
        let actor = self.actor();
        self.kernel
            .kernel
            .require_editor_opener(id, actor)
            .map_err(|e| capnp::Error::failed(format!("editor_quit failed: {e}")))?;
        let report = self
            .kernel
            .kernel
            .editor_close(id, actor)
            .await
            .map_err(|e| capnp::Error::failed(format!("editor_quit failed: {e}")))?;
        if let Some(e) = report.recovery_error {
            return Err(capnp::Error::failed(format!(
                "editor_quit: session {} closed; {e}",
                id.as_u64()
            )));
        }
        Ok(())
    }
}

/// T3 guard: verified live `OwnerUserKey` for `live_lineage_root(ctx)`.
pub(crate) struct OwnerInputGuard {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
    ctx: ContextId,
    principal: PrincipalId,
    session_id: SessionId,
    shell_policy: Option<ShellPolicy>,
}

pub(crate) struct ConsoleDraftGuard {
    input: OwnerInputGuard,
    policy: ShellPolicy,
}

impl ConsoleDraftGuard {
    pub(crate) async fn submit(self, expected_text: &str) -> Result<Result<BlockId, kaijutsu_types::Refusal>, capnp::Error> {
        let OwnerInputGuard { kernel, connection, ctx, principal, .. } = self.input;
        let draft = kernel.documents.draft_for_submission(ctx, principal)
            .map_err(|e| capnp::Error::failed(format!("read draft: {e}")))?;
        let Some(draft) = draft.filter(|draft| draft.content() == expected_text) else {
            return Ok(Err(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied,
                reason: "The console draft does not match the submitted text; nothing ran.".into(),
                subject: "submitShellDraft".into(),
                ask: None,
                remedy: Some("Review the current draft before submitting again.".into()),
            }));
        };
        let submission = crate::rpc::execute_console_draft(draft, ctx, principal, self.policy, &kernel, &connection).await?;
        Ok(match submission.refusal {
            None => Ok(submission.command_block_id),
            Some(refusal) => Err(refusal),
        })
    }
}

impl OwnerInputGuard {
    pub(crate) async fn submit_prompt(
        self,
        content: String,
        input_source: Option<String>,
    ) -> Result<(), capnp::Error> {
        kaijutsu_kernel::runtime::prompt::submit(
            &self.kernel.kernel,
            self.ctx,
            self.principal,
            self.session_id,
            kaijutsu_kernel::runtime::prompt::PromptSource::TextWithSource { content, input_source },
        )
        .await
        .map(|_| ())
        .map_err(|error| capnp::Error::failed(error.to_string()))
    }

    pub(crate) fn edit_input(self, pos: usize, insert: &str, delete: usize) -> Result<u64, capnp::Error> {
        self.kernel
            .documents
            .edit_draft(self.ctx, self.principal, pos, insert, delete)
            .map_err(|e| capnp::Error::failed(format!("edit_input failed: {e}")))?;
        Ok(self.kernel.documents.version(self.ctx).unwrap_or(0))
    }

    pub(crate) async fn submit_input(
        self,
        is_shell: bool,
        edge: Option<kaijutsu_types::InputEdge>,
    ) -> Result<Result<BlockId, kaijutsu_types::Refusal>, capnp::Error> {
        let is_shell = is_shell
            || self
                .kernel
                .kernel
                .kernel_db()
                .lock()
                .performed_by_person(self.ctx)
                .map_err(|e| capnp::Error::failed(format!("read the context's performer: {e}")))?;

        if is_shell {
            let policy = match self.kernel.kernel.broker().check_shell_facade(&self.ctx).await {
                Ok(policy) => policy,
                Err(e) => {
                    return match e.as_refusal() {
                        Some(r) => Ok(Err(r)),
                        None => Err(capnp::Error::failed(format!("shell: {e}"))),
                    };
                }
            };
            let draft = self
                .kernel
                .documents
                .draft_for_submission(self.ctx, self.principal)
                .map_err(|e| capnp::Error::failed(format!("read draft: {e}")))?
                .ok_or_else(|| capnp::Error::failed("input is empty".into()))?;
            let submission = crate::rpc::execute_shell_command(
                ShellSource::Draft(draft),
                self.ctx,
                self.principal,
                policy,
                true,
                &self.kernel,
                &self.connection,
            )
            .await?;
            Ok(match submission.refusal {
                None => Ok(submission.command_block_id),
                Some(refusal) => Err(refusal),
            })
        } else {
            use kaijutsu_kernel::runtime::prompt::SubmitError;
            match kaijutsu_kernel::runtime::prompt::submit(
                &self.kernel.kernel,
                self.ctx,
                self.principal,
                self.session_id,
                kaijutsu_kernel::runtime::prompt::PromptSource::Draft { edge },
            )
            .await
            {
                Ok(user_block_id) => Ok(Ok(user_block_id)),
                Err(SubmitError::Refused(refusal)) => Ok(Err(refusal)),
                Err(SubmitError::Failed(message)) => Err(capnp::Error::failed(message)),
            }
        }
    }

    pub(crate) async fn repl_attach(self, client_label: Option<String>) -> Result<kaijutsu_kernel::repl::ReplSnapshot, capnp::Error> {
        crate::rpc::require_context_exists(&self.kernel, self.ctx)?;
        let semantic_index = self.kernel.kj_dispatcher.semantic_index();
        let block_source = Arc::new(crate::rpc::BlockStoreSource(self.kernel.documents.clone()));
        let repl = self
            .kernel
            .kernel
            .repls()
            .get_or_create(
                &self.kernel.kj_dispatcher,
                self.ctx,
                self.principal,
                self.session_id,
                client_label,
                semantic_index,
                block_source,
            )
            .await
            .map_err(|e| capnp::Error::failed(format!("repl_attach: {e:#}")))?;
        Ok(repl.snapshot(&self.kernel.kernel).await)
    }

    pub(crate) async fn repl_exec(
        self,
        repl: Arc<kaijutsu_kernel::repl::ReplSession>,
        code: &str,
    ) -> Result<kaijutsu_kernel::repl::ReplExecReply, capnp::Error> {
        let policy = self
            .shell_policy
            .ok_or_else(|| capnp::Error::failed("repl_exec: missing shell facade admission".into()))?;
        if matches!(policy, ShellPolicy::ReadOnly) {
            return Err(capnp::Error::failed(
                "repl_exec: this context holds only shell_readonly; the persistent REPL is writable".into(),
            ));
        }
        repl.execute_for_context(&self.kernel.kernel, code, self.session_id, self.ctx)
            .await
            .map_err(capnp::Error::failed)
    }

    pub(crate) async fn repl_reset(
        self,
        repl_id: kaijutsu_kernel::repl::ReplId,
    ) -> Result<kaijutsu_kernel::repl::ReplSnapshot, capnp::Error> {
        let semantic_index = self.kernel.kj_dispatcher.semantic_index();
        let block_source = Arc::new(crate::rpc::BlockStoreSource(self.kernel.documents.clone()));
        let fresh = self
            .kernel
            .kernel
            .repls()
            .reset(
                &self.kernel.kj_dispatcher,
                repl_id,
                self.principal,
                self.session_id,
                semantic_index,
                block_source,
            )
            .await
            .map_err(|e| capnp::Error::failed(format!("repl_reset: {e:#}")))?;
        Ok(fresh.snapshot(&self.kernel.kernel).await)
    }
}

/// Authorized block-authoring guard minted by either `admit_owner_block_author`
/// (T3) or `admit_session_mirror` (separate non-T3 hook-mirror/sidecar path).
pub(crate) struct BlockAuthorGuard {
    kernel: SharedKernel,
    ctx: ContextId,
    author: PrincipalId,
}

impl BlockAuthorGuard {
    pub(crate) fn is_topic(&self) -> bool {
        self.kernel
            .documents
            .get(self.ctx)
            .is_some_and(|entry| entry.kind == kaijutsu_types::DocKind::Topic)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn author(
        self,
        source: Option<kaijutsu_types::SourcePos>,
        parent_id: Option<&BlockId>,
        after_id: Option<&BlockId>,
        role: kaijutsu_types::Role,
        kind: kaijutsu_types::BlockKind,
        status: kaijutsu_types::Status,
        content: String,
        content_type: kaijutsu_types::ContentType,
        tool_name: String,
        tool_input_raw: &str,
        tool_kind: Option<kaijutsu_types::ToolKind>,
    ) -> Result<BlockId, String> {
        let store = &self.kernel.documents;
        // A mirrored block appends at the end, keyed by its log position.
        if let Some(at) = source {
            let tool_input = if tool_input_raw.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(tool_input_raw).map_err(|e| format!("tool_input is not valid JSON: {e}"))?
            };
            return store
                .append_mirrored(self.ctx, at, kaijutsu_kernel::block_store::MirroredInsert {
                    parent_id: parent_id.copied(),
                    role,
                    kind,
                    content,
                    status,
                    content_type,
                    author: self.author,
                    tool_name,
                    tool_input,
                    tool_kind,
                })
                .map_err(|e| e.to_string());
        }
        match kind {
            kaijutsu_types::BlockKind::ToolCall => {
                let tool_input: serde_json::Value = if tool_input_raw.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_str(tool_input_raw)
                        .map_err(|e| format!("tool_input is not valid JSON: {e}"))?
                };
                store
                    .insert_tool_call_as(
                        self.ctx,
                        parent_id,
                        after_id,
                        tool_name,
                        tool_input,
                        tool_kind,
                        Some(self.author),
                        None,
                        Some(role),
                    )
                    .map_err(|e| e.to_string())
            }
            kaijutsu_types::BlockKind::ToolResult => {
                let Some(call_id) = parent_id else {
                    return Err(
                        "a ToolResult needs its ToolCall's id as parentId — without it the pair is \
                         unlinked and the UI cannot associate them"
                            .to_string(),
                    );
                };
                store
                    .insert_tool_result_as(
                        self.ctx,
                        call_id,
                        after_id,
                        content,
                        status,
                        None,
                        tool_kind,
                        Some(self.author),
                        None,
                    )
                    .map_err(|e| e.to_string())
            }
            _ => store
                .insert_block_as(
                    self.ctx,
                    parent_id,
                    after_id,
                    role,
                    kind,
                    content,
                    status,
                    content_type,
                    Some(self.author),
                )
                .map_err(|e| e.to_string()),
        }
    }
}

pub(crate) struct ContextMcpGuard {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
    ctx: ContextId,
}

impl ContextMcpGuard {
    pub(crate) async fn declare(
        self,
        specs: Vec<kaijutsu_kernel::mcp::ContextMcpServerSpec>,
    ) -> Result<Vec<kaijutsu_kernel::mcp::InstanceId>, kaijutsu_kernel::mcp::ContextMcpError> {
        let kernel = self.kernel.kernel.clone();
        let owner = {
            let mut conn = self.connection.borrow_mut();
            conn.record_context_mcp(kernel.clone());
            conn.session_id
        };
        kernel.context_mcp().declare(&kernel, self.ctx, owner, specs).await
    }
}

/// T3b guard for console-level assist operations.
pub(crate) struct ConsoleOwnerGuard {
    kernel: Arc<Kernel>,
    owner: PrincipalId,
    origin: HumanOrigin,
    console: ContextId,
}

impl ConsoleOwnerGuard {
    pub(crate) fn status(&self) -> Result<kaijutsu_kernel::runtime::console_assist::AssistState, String> {
        kaijutsu_kernel::runtime::console_assist::status(&self.kernel, self.owner, self.console)
    }

    pub(crate) async fn submit(
        self,
        text: &str,
    ) -> Result<kaijutsu_kernel::runtime::console_assist::SubmitReceipt, kaijutsu_kernel::runtime::console_assist::SubmitError> {
        kaijutsu_kernel::runtime::console_assist::submit(&self.kernel, self.origin, self.console, text).await
    }

    pub(crate) fn stop(self) -> Result<kaijutsu_kernel::runtime::console_assist::StopReceipt, String> {
        kaijutsu_kernel::runtime::console_assist::stop(&self.kernel, self.origin, self.console)
    }
}

/// T3b guard for console-assist proposal decisions.
pub(crate) struct ConsoleProposalGuard {
    kernel: Arc<Kernel>,
    origin: HumanOrigin,
}

impl ConsoleProposalGuard {
    pub(crate) async fn decide(
        self,
        ask_id: &str,
        allow: bool,
    ) -> Result<kaijutsu_kernel::runtime::console_assist::DecideReceipt, kaijutsu_kernel::runtime::console_assist::DecideError> {
        kaijutsu_kernel::runtime::console_assist::decide(&self.kernel, self.origin, ask_id, allow).await
    }
}

/// T4 guard pairing `principal` with live `is_user_key()`.
pub(crate) struct LedgerActorGuard {
    kernel: Arc<Kernel>,
    reader: Reader,
    principal: PrincipalId,
    user_key: bool,
}

impl LedgerActorGuard {
    pub(crate) fn decide_ask(
        self,
        request_id: &str,
        verdict: kaijutsu_types::AskVerdict,
        remember: Option<kaijutsu_types::Remember>,
    ) -> Result<kaijutsu_types::AskAnswered, kaijutsu_types::AskAnswerFailure> {
        let mut outcome = kaijutsu_kernel::kj::ledger::decide_ask(
            &self.kernel,
            self.principal,
            None,
            request_id,
            verdict,
            remember,
            self.user_key,
        );
        if let Ok(answered) = &mut outcome {
            self.reader.conceal_asks(&self.kernel, std::slice::from_mut(&mut answered.summary));
        }
        outcome
    }

    pub(crate) fn escalate_ask(
        self,
        request_id: &str,
        to: Option<PrincipalId>,
    ) -> Result<kaijutsu_types::AskAnswered, kaijutsu_types::AskAnswerFailure> {
        let mut outcome = kaijutsu_kernel::kj::ledger::escalate_ask(
            &self.kernel,
            self.principal,
            request_id,
            to,
            self.user_key,
        );
        if let Ok(answered) = &mut outcome {
            self.reader.conceal_asks(&self.kernel, std::slice::from_mut(&mut answered.summary));
        }
        outcome
    }
}

/// T5 guard for audio-node and rig-presence operations.
pub(crate) struct AudioNodeGuard {
    kernel: SharedKernel,
    connection: Rc<RefCell<ConnectionState>>,
    principal: PrincipalId,
}

pub(crate) const MAX_AUDIO_CAS_CHUNK_BYTES: u32 = 256 * 1024;

// Disk ranges do not run on the SSH executor. Bound blocking work even if a
// rig pipelines reads or disconnects while a disk operation is outstanding.
async fn audio_cas_io<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, VfsErrorKind> + Send + 'static,
) -> Result<T, VfsErrorKind> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
    let slot = SLOTS.try_acquire().map_err(|_| VfsErrorKind::Io)?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        op()
    }).await.map_err(|_| VfsErrorKind::Io)?
}

/// A single admitted CAS digest, with no filesystem descriptor or caller path.
/// The connection in `rig` supplies standing on every read.
pub(crate) struct AudioCasReadGuard {
    rig: AudioNodeGuard,
    hash: String,
    path: std::path::PathBuf,
    size: u64,
}

impl AudioCasReadGuard {
    pub(crate) fn size(&self) -> u64 { self.size }

    fn require_current_grant(&self) -> Result<(), VfsErrorKind> {
        use kaijutsu_kernel::kernel_db::CasHashAuth;
        self.rig.require_live_audio_cas()?;
        let reader = self.rig.audio_cas_read(&self.hash).reader();
        match self.rig.kernel.kernel_db.lock().authorize_cas_hash(self.hash.as_str(), &reader) {
            Ok(CasHashAuth::Allowed) => Ok(()),
            Ok(CasHashAuth::ArtifactDenied) => Err(VfsErrorKind::NotFound),
            Ok(CasHashAuth::ReadsCasOff) => Err(VfsErrorKind::PermissionDenied),
            Err(_) => Err(VfsErrorKind::Io),
        }
    }

    pub(crate) async fn read(&self, offset: u64, length: u32) -> Result<Vec<u8>, VfsErrorKind> {
        self.require_current_grant()?;
        if !(1..=MAX_AUDIO_CAS_CHUNK_BYTES).contains(&length)
            || offset.checked_add(u64::from(length)).is_none_or(|end| end > self.size)
        {
            return Err(VfsErrorKind::InvalidPath);
        }
        let cas = kaijutsu_kernel::vfs::CasFs::new(self.rig.kernel.kernel.cas().clone());
        let path = self.path.clone();
        let data = audio_cas_io(move || {
            futures::executor::block_on(cas.read(&path, offset, length)).map_err(|e| e.kind())
        }).await?;
        self.require_current_grant()?;
        if data.len() != length as usize {
            return Err(VfsErrorKind::Io);
        }
        Ok(data)
    }
}

impl AudioNodeGuard {
    fn require_live_audio_cas(&self) -> Result<(), VfsErrorKind> {
        if self.cancel_token().is_cancelled() || !is_live_rig(&self.reader(), &self.kernel.kernel_db, self.principal) {
            return Err(VfsErrorKind::PermissionDenied);
        }
        Ok(())
    }

    fn audio_cas_read<'a>(&self, hash: &'a str) -> kaijutsu_kernel::kernel_db::CasRead<'a> {
        kaijutsu_kernel::kernel_db::CasRead {
            requester: self.principal,
            performer: self.principal,
            context: None,
            hash: Some(hash),
            route: kaijutsu_kernel::kernel_db::CasReadRoute::RpcVfs,
            owner_user_key: false,
        }
    }

    pub(crate) fn report_clock_estimate(
        self,
        ctx: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: String,
    ) -> Result<(), capnp::Error> {
        if !(beat.is_finite()
            && (0.0..=crate::clock::ModeledClock::MAX_ESTIMATE_BEAT).contains(&beat))
        {
            return Err(capnp::Error::failed(format!(
                "reportClockEstimate: invalid beat {beat}"
            )));
        }
        if !(tempo_bps.is_finite()
            && tempo_bps > 0.0
            && tempo_bps <= crate::clock::ModeledClock::MAX_ESTIMATE_TEMPO_BPS)
        {
            return Err(capnp::Error::failed(format!(
                "reportClockEstimate: invalid tempo_bps {tempo_bps}"
            )));
        }
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        if epoch_ns > now_ns.saturating_add(5_000_000_000) {
            return Err(capnp::Error::failed(
                "reportClockEstimate: epoch_ns is too far in the future".into(),
            ));
        }
        if !self.kernel.kernel.send_clock_estimate(ctx, beat, tempo_bps, epoch_ns, source) {
            return Err(capnp::Error::failed("no beat scheduler is running".into()));
        }
        Ok(())
    }

    pub(crate) fn report_midi_presence(
        self,
        device: &str,
        present: bool,
        backend: &str,
        ports: Vec<kaijutsu_kernel::midi_presence::MidiPortFact>,
        epoch_ns: u64,
        sink_host: String,
    ) -> Result<kaijutsu_kernel::midi_presence::Recorded, capnp::Error> {
        use kaijutsu_kernel::midi_presence::{MidiPresenceRecord, SinkAttribution};
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        if epoch_ns > now_ns.saturating_add(5_000_000_000) {
            return Err(capnp::Error::failed(
                "reportMidiPresence: epoch_ns is too far in the future".into(),
            ));
        }
        let store = self.kernel.kernel.midi_presence().clone();
        let connection = {
            let mut conn = self.connection.borrow_mut();
            conn.attach_midi_presence(store.clone());
            conn.session_id
        };
        let record = MidiPresenceRecord::from_sink(
            device,
            present,
            backend,
            ports,
            epoch_ns,
            SinkAttribution::new(connection, sink_host),
        );
        store
            .record(record)
            .map_err(|e| capnp::Error::failed(format!("reportMidiPresence: {e}")))
    }

    pub(crate) fn report_audio_inventory(
        self,
        node: &str,
        revision: u64,
        observed_epoch_ns: u64,
        report: &[u8],
    ) -> Result<(kaijutsu_kernel::audio_inventory::Recorded, SessionId), capnp::Error> {
        let store = self.kernel.kernel.audio_inventory().clone();
        let connection = {
            let mut conn = self.connection.borrow_mut();
            conn.attach_audio_inventory(store.clone());
            conn.session_id
        };
        let received_epoch_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let recorded = store
            .record(node, connection, revision, observed_epoch_ns, report, received_epoch_ns)
            .map_err(|e| capnp::Error::failed(format!("reportAudioInventory: {e}")))?;
        Ok((recorded, connection))
    }

    pub(crate) fn attach_audio_node(
        self,
        node: &str,
        instance: &str,
        tx: tokio::sync::mpsc::Sender<kaijutsu_kernel::audio_nodes::AudioRequest>,
    ) -> Result<kaijutsu_kernel::PeerInfo, capnp::Error> {
        let kernel_arc = self.kernel.kernel.clone();
        let (peer_info, audio_info) = kernel_arc
            .attach_audio_node(node, instance, self.principal, tx)
            .map_err(|e| capnp::Error::failed(format!("attachAudioNode: {e}")))?;
        let mut conn = self.connection.borrow_mut();
        conn.record_peer_attachment(
            kernel_arc.clone(),
            kaijutsu_kernel::peer_key(node, instance),
            peer_info.attach_id,
        );
        conn.record_audio_attachment(kernel_arc, instance.to_owned(), audio_info.attach_id);
        Ok(peer_info)
    }

    pub(crate) fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.connection.borrow().cancel_token()
    }

    pub(crate) fn disconnect_token(&self) -> DisconnectToken {
        self.connection.borrow().disconnect_token()
    }

    pub(crate) fn kernel_id(&self) -> kaijutsu_types::KernelId {
        self.kernel.id
    }

    pub(crate) fn kernel_arc(&self) -> Arc<Kernel> {
        self.kernel.kernel.clone()
    }

    pub(crate) fn kernel_db_arc(&self) -> Arc<parking_lot::Mutex<KernelDb>> {
        self.kernel.kernel_db.clone()
    }

    pub(crate) fn reader(&self) -> Reader {
        Reader::of(&self.connection.borrow())
    }

    pub(crate) fn principal(&self) -> PrincipalId {
        self.principal
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.connection.borrow().session_id
    }

    /// Enroll this connection in `MidiExchangeRegistry` with per-exchange live
    /// rig standing re-verification, scoped to `sub_cancel` so aborting or
    /// replacing the paired `subscribeAudioEvents` stream cleans it up immediately.
    pub(crate) fn enroll_audio_exchange(
        &self,
        callback: crate::audio_capnp::audio_events::Client,
        sub_cancel: tokio_util::sync::CancellationToken,
    ) {
        let registry = self.kernel.kernel.midi_exchange().clone();
        let connection = {
            let mut conn = self.connection.borrow_mut();
            conn.attach_midi_exchange(registry.clone());
            conn.session_id
        };
        let reader = self.reader();
        let kernel_db = self.kernel.kernel_db.clone();
        let principal = self.principal;
        let check_standing: crate::rpc::StandingCheck = Box::new(move || {
            is_live_rig(&reader, &kernel_db, principal)
        });
        crate::rpc::spawn_midi_exchange_bridge(
            registry,
            connection,
            callback,
            sub_cancel,
            check_standing,
        );
    }

    /// Subscribe exclusively to the musical-time FlowBus topics (`block.render_cue`
    /// and `block.beat_sync`) so audio rigs never receive conversation block traffic.
    pub(crate) fn subscribe_audio_timing_streams(
        &self,
    ) -> (
        kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::BlockFlow>,
        kaijutsu_kernel::flows::Subscription<kaijutsu_kernel::BlockFlow>,
    ) {
        let flows = self.kernel.kernel.block_flows();
        (
            flows.subscribe("block.render_cue"),
            flows.subscribe("block.beat_sync"),
        )
    }

    pub(crate) fn register_audio_subscription(
        &self,
        instance: String,
        handle: tokio::task::AbortHandle,
        generation: u64,
    ) -> (
        Arc<parking_lot::Mutex<std::collections::HashMap<crate::rpc::SubscriptionKey, crate::rpc::SubscriptionEntry>>>,
        crate::rpc::SubscriptionKey,
        crate::rpc::SubscriptionRegistration,
    ) {
        let registry = self.kernel.subscription_registry.clone();
        let key = (crate::rpc::SubscriptionKind::Audio, self.principal, instance);
        let outcome = crate::rpc::register_subscription(
            &registry,
            key.clone(),
            self.session_id(),
            handle,
            generation,
        );
        (registry, key, outcome)
    }

    /// Read one audio-allowed config or CAS file through the kernel's
    /// `AuthorityGuard`-wrapped VFS.
    ///
    /// Restricted strictly to:
    /// - `/config/midi/**`
    /// - `/config/client/audio.toml` and `/config/client/<host>/audio.toml`
    /// - `/config/client/<host>/metronome.toml`
    /// - `/v/cas/**` (subject to the character's CAS read switch)
    ///
    /// Rejects symlinks at every path component under the mount so an
    /// allowlisted filename symlinked to a non-audio file is refused.
    pub(crate) async fn read_audio_config(
        &self,
        path: &str,
    ) -> Result<Vec<u8>, kaijutsu_types::VfsErrorKind> {
        use kaijutsu_kernel::VfsOps;
        if !is_allowed_audio_config_path(path) {
            return Err(kaijutsu_types::VfsErrorKind::PermissionDenied);
        }
        let vfs = self.kernel.kernel.vfs();
        reject_symlinks_on_audio_path(vfs.as_ref(), path).await?;
        let p = std::path::Path::new(path);
        if let Some(hash) = kaijutsu_kernel::vfs::cas_object_at(p) {
            let hash_str = hash.to_string();
            let read = kaijutsu_kernel::kernel_db::CasRead {
                requester: self.principal,
                performer: self.principal,
                context: None,
                hash: Some(&hash_str),
                route: kaijutsu_kernel::kernel_db::CasReadRoute::RpcVfs,
                owner_user_key: self.reader().is_user_key(),
            };
            if let Err(stop) = self.kernel.kernel_db.lock().cas_read_allowed(&read) {
                return Err(match stop {
                    kaijutsu_kernel::kernel_db::CasReadStop::NotFound(_) => {
                        kaijutsu_types::VfsErrorKind::NotFound
                    }
                    kaijutsu_kernel::kernel_db::CasReadStop::Refused(_) => {
                        kaijutsu_types::VfsErrorKind::PermissionDenied
                    }
                    kaijutsu_kernel::kernel_db::CasReadStop::Unrecorded(_) => {
                        kaijutsu_types::VfsErrorKind::Io
                    }
                });
            }
        }
        vfs.read_all(p).await.map_err(|e| e.kind())
    }

    /// Read all MIDI device profile files under `/config/midi/devices`.
    pub(crate) async fn list_midi_profiles(&self) -> Result<Vec<(String, String)>, capnp::Error> {
        use kaijutsu_kernel::VfsOps;
        let dir_str = format!("{}/devices", kaijutsu_types::paths::MIDI_ROOT);
        let vfs = self.kernel.kernel.vfs();
        reject_symlinks_on_audio_path(vfs.as_ref(), &dir_str)
            .await
            .map_err(|kind| capnp::Error::failed(format!("listMidiProfiles: {kind:?}")))?;
        let snap = vfs
            .snapshot(std::path::Path::new(&dir_str), 1, 256)
            .await
            .map_err(|e| capnp::Error::failed(format!("listMidiProfiles: {e}")))?;
        let mut profiles = Vec::new();
        for child in &snap.root.children {
            if child.kind != kaijutsu_kernel::FileType::File {
                continue;
            }
            if child.name.contains('/') || child.name == "." || child.name == ".." {
                continue;
            }
            let path = format!("{dir_str}/{}", child.name);
            if reject_symlinks_on_audio_path(vfs.as_ref(), &path).await.is_err() {
                continue;
            }
            let bytes = vfs
                .read_all(std::path::Path::new(&path))
                .await
                .map_err(|e| capnp::Error::failed(format!("listMidiProfiles ({path}): {e}")))?;
            let content = String::from_utf8(bytes)
                .map_err(|e| capnp::Error::failed(format!("listMidiProfiles ({path}): {e}")))?;
            profiles.push((child.name.clone(), content));
        }
        Ok(profiles)
    }
}

/// Reject any symlink component along an allowlisted audio config path so a
/// symlinked filename cannot redirect reads to a non-audio file in the mount.
async fn reject_symlinks_on_audio_path(
    vfs: &dyn kaijutsu_kernel::VfsOps,
    path: &str,
) -> Result<(), kaijutsu_types::VfsErrorKind> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut prefix = String::new();
    for (idx, seg) in parts.iter().enumerate() {
        prefix.push('/');
        prefix.push_str(seg);
        // Check from depth 2 onward (`/config/midi`, `/config/midi/...`,
        // `/config/client/...`, `/v/cas/...`).
        if idx < 1 {
            continue;
        }
        let p = std::path::Path::new(&prefix);
        match vfs.readlink(p).await {
            Ok(_) => return Err(kaijutsu_types::VfsErrorKind::PermissionDenied),
            Err(e) if e.kind() == kaijutsu_types::VfsErrorKind::PermissionDenied => {
                return Err(kaijutsu_types::VfsErrorKind::PermissionDenied);
            }
            Err(_) => {}
        }
        if let Ok(attr) = vfs.getattr(p).await
            && attr.kind == kaijutsu_kernel::FileType::Symlink
        {
            return Err(kaijutsu_types::VfsErrorKind::PermissionDenied);
        }
    }
    Ok(())
}

/// Strict allowlist for `Audio.readAudioConfig`. Rejects relative paths,
/// `.` / `..` traversal components, and everything outside audio config / CAS.
pub(crate) fn is_allowed_audio_config_path(path: &str) -> bool {
    if !path.starts_with('/') || path.contains('\0') {
        return false;
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|seg| *seg == "." || *seg == "..") {
        return false;
    }
    match parts.as_slice() {
        ["config", "midi", ..] => true,
        ["config", "client", "audio.toml"] => true,
        ["config", "client", _client, "audio.toml" | "metronome.toml"] => true,
        ["v", "cas", ..] => true,
        _ => false,
    }
}

/// The identity rule for an audio node: `node` is `audio/<host>` and the
/// connection's principal is the live character of exactly that name.
pub(crate) fn require_audio_node_identity(
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    principal: PrincipalId,
    node: &str,
    rpc: &str,
) -> Result<(), String> {
    if !kaijutsu_kernel::audio_nodes::is_audio_node_name(node) {
        return Err(format!("{rpc}: '{node}' is not an audio node name; expected audio/<host>"));
    }
    let db = kernel_db.lock();
    match db.get_character(principal) {
        Ok(Some(row)) if row.name == node && row.retired_at.is_some() => {
            Err(format!("{rpc}: the character '{node}' is retired; an audio node needs a live character"))
        }
        Ok(Some(row)) if row.name == node => Ok(()),
        Ok(_) => Err(format!(
            "{rpc}: this connection is '{}', not the character '{node}'; the audio daemon \
             must authenticate with a key bound to the character '{node}'",
            db.name_for(principal)
        )),
        Err(e) => Err(format!("{rpc}: cannot read the character table: {e}")),
    }
}

/// Whether the connection still holds the audio key of a live `audio/<host>`
/// character. Read per call and per event, so a revocation takes effect.
pub(crate) fn is_live_rig(reader: &Reader, kernel_db: &Arc<parking_lot::Mutex<KernelDb>>, principal: PrincipalId) -> bool {
    reader.is_audio_key() && is_live_audio_node_principal(kernel_db, principal)
}

/// True when `principal` is a live character matching `audio/<host>`.
pub(crate) fn is_live_audio_node_principal(
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    principal: PrincipalId,
) -> bool {
    let db = kernel_db.lock();
    matches!(
        db.get_character(principal),
        Ok(Some(row)) if row.retired_at.is_none() && kaijutsu_kernel::audio_nodes::is_audio_node_name(&row.name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_inventory_covers_every_subsystem_method_with_unique_ordinals() {
        // Parse every `interface <Name> { <method> @<ordinal>(...); }` from the
        // actual workspace `.capnp` schema files so any schema drift fails loudly.
        let schemas: &[(&str, &str)] = &[
            ("ui.capnp", include_str!("../../../schema/ui.capnp")),
            ("console.capnp", include_str!("../../../schema/console.capnp")),
            ("control.capnp", include_str!("../../../schema/control.capnp")),
            ("audio.capnp", include_str!("../../../schema/audio.capnp")),
            ("video.capnp", include_str!("../../../schema/video.capnp")),
            ("xr.capnp", include_str!("../../../schema/xr.capnp")),
        ];

        let mut schema_methods: HashSet<(String, u16, String)> = HashSet::new();
        for (fname, body) in schemas {
            let mut cur_iface: Option<String> = None;
            let mut depth: i32 = 0;
            for raw_line in body.lines() {
                let line = raw_line.split('#').next().unwrap_or("").trim();
                if line.is_empty() {
                    continue;
                }
                if cur_iface.is_none() {
                    if let Some(rest) = line.strip_prefix("interface ")
                        && let Some((name, _)) = rest.split_once('{')
                    {
                        cur_iface = Some(name.trim().to_string());
                        depth = 1;
                    }
                    continue;
                }
                let opens = line.chars().filter(|&c| c == '{').count() as i32;
                let closes = line.chars().filter(|&c| c == '}').count() as i32;
                if depth == 1
                    && let Some((lhs, _rhs)) = line.split_once('(')
                    && let Some((method_raw, ord_raw)) = lhs.split_once('@')
                {
                    let method = method_raw.trim();
                    let ord_str = ord_raw.trim();
                    if !method.is_empty()
                        && method.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        && let Ok(ordinal) = ord_str.parse::<u16>()
                    {
                        let iface = cur_iface.as_ref().unwrap().clone();
                        assert!(
                            schema_methods.insert((iface.clone(), ordinal, method.to_string())),
                            "duplicate method {iface}@{ordinal} {method} in {fname}"
                        );
                    }
                }
                depth += opens - closes;
                if depth <= 0 {
                    cur_iface = None;
                    depth = 0;
                }
            }
        }
        assert!(!schema_methods.is_empty(), "parsed zero methods from workspace .capnp schemas");

        let mut inv_methods: HashSet<(String, u16, String)> = HashSet::new();
        let mut seen_ordinals: HashSet<(&str, u16)> = HashSet::new();
        for entry in RPC_INVENTORY {
            assert!(!entry.method.is_empty(), "empty method name at {}@{}", entry.interface, entry.ordinal);
            assert!(
                seen_ordinals.insert((entry.interface, entry.ordinal)),
                "duplicate ordinal {}@{}",
                entry.interface,
                entry.ordinal
            );
            inv_methods.insert((
                entry.interface.to_string(),
                entry.ordinal,
                entry.method.to_string(),
            ));
        }

        let missing_from_inventory: Vec<_> = schema_methods.difference(&inv_methods).collect();
        let extra_in_inventory: Vec<_> = inv_methods.difference(&schema_methods).collect();
        assert!(
            missing_from_inventory.is_empty() && extra_in_inventory.is_empty(),
            "RPC_INVENTORY drifted from workspace .capnp schemas!\n  missing from RPC_INVENTORY: {missing_from_inventory:#?}\n  extra in RPC_INVENTORY: {extra_in_inventory:#?}"
        );

        for read_method in ["subscribeLedgerEvents", "listAsks", "getAsk", "readText"] {
            let entry = RPC_INVENTORY.iter().find(|e| e.method == read_method).unwrap();
            assert_eq!(entry.tier, RpcTier::T1, "{read_method} must match its T1 read gate");
        }
        let callbacks: HashSet<_> = RPC_INVENTORY.iter().filter_map(|e| e.callback).collect();
        assert_eq!(
            callbacks,
            HashSet::from([
                "BlockEvents",
                "ContextObserver",
                "EditorEvents",
                "TurnEvents",
                "LedgerEvents",
                "AudioNodeCommands",
                "AudioEvents",
                "Headset",
            ])
        );
        let caps: HashSet<_> = RPC_INVENTORY.iter().filter_map(|e| e.returns_capability).collect();
        assert_eq!(
            caps,
            HashSet::from(["UiKernel", "Vfs", "Console", "Control", "Audio", "AudioCasReader", "Video", "XrSession"])
        );
    }

    #[test]
    fn audio_config_allowlist_permits_only_audio_config_and_cas() {
        for ok in [
            "/config/midi/devices/minibrute.toml",
            "/config/client/audio.toml",
            "/config/client/default/audio.toml",
            "/config/client/studio/audio.toml",
            "/config/client/default/metronome.toml",
            "/v/cas/ab/cdef0123",
        ] {
            assert!(is_allowed_audio_config_path(ok), "expected allowed: {ok}");
        }
        for bad in [
            "/config/rc/person/authority.toml",
            "/config/kernel/models.toml",
            "/config/client/default/theme.toml",
            "/config/midi/../rc/person/authority.toml",
            "/etc/passwd",
            "config/midi/devices/a",
            "/config/client/a/b/audio.toml",
        ] {
            assert!(!is_allowed_audio_config_path(bad), "expected denied: {bad}");
        }
    }

    #[tokio::test]
    async fn audio_read_config_denies_private_artifact_hash_outside_scope() {
        use kaijutsu_cas::ContentStore;
        use kaijutsu_kernel::kernel_db::{
            ArtifactSourceKind, CharacterRow, GrantMode, GrantScope, NewArtifactOrigin,
            PutArtifactParams, RetentionClass,
        };

        let dir = tempfile::tempdir().unwrap();
        {
            let db = kaijutsu_kernel::kernel_db::KernelDb::open(dir.path().join("kernel.db")).unwrap();
            db.insert_character(&CharacterRow {
                principal_id: PrincipalId::new(),
                name: "tester".into(),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None,
                root: true,
                root_ctx: None,
                rc_dir: Some("tester".into()),
                console_ctx: None,
                mcp_hub_ctx: None,
            })
            .unwrap();
        }
        let tester_rc = dir.path().join("config/rc/tester");
        std::fs::create_dir_all(&tester_rc).unwrap();
        std::fs::write(
            tester_rc.join("authority.toml"),
            kaijutsu_kernel::authority_seed::authority_template("person").unwrap(),
        )
        .unwrap();
        let shared = crate::rpc::create_shared_kernel(
            None,
            &crate::config_mounts::ConfigMounts::new(dir.path().join("config")),
            Some(dir.path()),
            &[],
            &[],
        )
        .await
        .unwrap();
        let hash = shared
            .kernel
            .cas()
            .store(b"private-soundfont-draft", "application/octet-stream")
            .unwrap();
        let vfs_path = format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix());

        let author = PrincipalId::new();
        let rig = PrincipalId::new();
        let art_id = {
            let db = shared.kernel_db.lock();
            for (p, name) in [(author, "author"), (rig, "audio/studio")] {
                db.insert_character(&CharacterRow {
                    principal_id: p,
                    name: name.into(),
                    created_at: 0,
                    retired_at: None,
                    handoff_ctx: None,
                    root: false,
                    root_ctx: None,
                    rc_dir: None,
                    console_ctx: None,
                    mcp_hub_ctx: None,
                })
                .unwrap();
            }
            let (art, _) = db
                .create_artifact(PutArtifactParams {
                    artifact_id: None,
                    subject: "Private draft".into(),
                    filename: None,
                    retention_class: RetentionClass::SessionWork,
                    content_hash: hash.to_string(),
                    mime_type: "application/octet-stream".into(),
                    size_bytes: 23,
                    note: None,
                    request_key: None,
                    origin: NewArtifactOrigin {
                        actor_id: author,
                        requester_id: author,
                        context_id: Some(ContextId::new()),
                        block_key: None,
                        turn_id: None,
                        tool_call_key: None,
                        source_kind: ArtifactSourceKind::Put,
                        source_path: None,
                    },
                })
                .unwrap();
            art.artifact_id
        };

        let auth_db = Arc::new(parking_lot::Mutex::new(
            crate::auth_db::AuthDb::open(dir.path().join("auth.db")).unwrap(),
        ));
        let rig_key = russh::keys::PrivateKey::random(
            &mut rand::rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let key_fp = auth_db
            .lock()
            .add_key_with_role(rig, rig_key.public_key(), Some("rig"), crate::auth_db::KeyRole::Audio)
            .unwrap();
        let mut conn_state = crate::rpc::ConnectionState::new(
            rig,
            Some(key_fp),
            shared.session_contexts.clone(),
        );
        conn_state.keyring = Some(auth_db);
        let conn = std::rc::Rc::new(std::cell::RefCell::new(conn_state));
        let guard = AudioNodeGuard {
            kernel: shared.clone(),
            connection: conn,
            principal: rig,
        };

        // Private artifact hash MUST be refused opaquely as NotFound by Audio.readAudioConfig.
        let denied = guard.read_audio_config(&vfs_path).await.unwrap_err();
        assert_eq!(denied, kaijutsu_types::VfsErrorKind::NotFound);

        // Sharing with `house` allows the audio rig to read it.
        shared
            .kernel_db
            .lock()
            .create_artifact_grant(&art_id, GrantMode::ThisRevision, 1, GrantScope::House, "", author)
            .unwrap();
        let bytes = guard.read_audio_config(&vfs_path).await.unwrap();
        assert_eq!(bytes, b"private-soundfont-draft");
    }
}
