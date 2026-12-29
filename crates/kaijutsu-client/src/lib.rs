//! Kaijutsu RPC client library
//!
//! Provides typed Cap'n Proto RPC client for connecting to kaijutsu servers.
//! Can connect via SSH (to remote servers) or Unix socket (for testing).

pub mod actor;
pub mod ask_arming;
pub mod colon;
pub mod console_assist;
pub mod constants;
pub mod context_create;
pub mod context_feed;
pub mod document_store;
pub mod draft_ledger;
pub mod draft_outbox;
pub mod editor_outbox;
pub mod follow;
pub mod kernel_clock;
pub mod key_select;
pub mod ledger;
mod ledger_wire;
pub mod local_draft;
pub mod midi_exchange;
mod outbox_error;
pub mod rank;
pub mod rehydrate;
pub mod rpc;
pub mod session_attach;
pub mod sftp;
pub mod share_server;
pub mod ssh;
pub mod subscriptions;
pub mod turn_liveness;

pub use kaijutsu_wire::{
    audio_capnp, common_capnp, console_capnp, control_capnp, ui_capnp, video_capnp, xr_capnp,
};

pub use actor::{
    ActorHandle, AudioNodeInvocation, CallError, NotReadyReason, PeerAttachResult, PeerConfig,
    UnansweredCommands, spawn_actor, spawn_actor_thread, spawn_audio_actor,
    spawn_audio_actor_thread,
};
pub use rpc::{
    AskAnswer, AskListing, AuthorBlock, ContextCost, ContextHud, ContextInfo, ContextMcpRefusal,
    ContextMcpServerDecl, ContextMembership,
    EditorKeysReply, EditorState, EditorYank, FileAttr, Identity, InputState, KernelHandle, 
    PeerInfo, 
    ReplEntry, ReplExecReply, ReplJobInfo, ReplJobKind, ReplSnapshot,
    RpcClient, RpcError, ShellSubmission, SkillMetadata,
    SnapshotNode, SnapshotResult, StagedDriftInfo, SubmitResult, ToolSchema, TrackInfo,
    VfsFileType,
};
pub use context_feed::{
    ContextChange, ContextDelivery, ContextMirror, FeedEvent, HydrateError, MAX_BUFFERED_DELIVERIES, MirrorError,
    VersionedChange, context_feed_channel,
};
pub use context_create::{ArchiveError, CreateContextError, CreatedContext, ParentChoice, ParentSource, archive_runs_from, choose_parent, context_archive_argv, context_create_argv, context_id_from_create_result};
pub use session_attach::{AttachError, AttachedSession, SessionAttach};
pub use document_store::{DocumentEntry, DocumentStore, FeedSignal};
pub use rehydrate::{RehydrateKind, RehydrateRequest, RehydrateTracker};
pub use draft_outbox::{DraftEdit, DraftOutbox, DraftSink};
pub use editor_outbox::{EditorOutbox, EditorSink};
pub use colon::{kj_argv, vi_statement};
pub use follow::follow_target;
pub use outbox_error::OutboxError;
pub use ledger::{LedgerPush, LedgerState};
pub use local_draft::{DraftPhase, LocalDraft};
pub use ask_arming::{ASK_ARM_DELAY, ASK_ARM_TYPING_HOLD, AskArming};
pub use kernel_clock::{KernelClockHandle, local_epoch_ns};
pub use key_select::{KeySelectError, resolve_key_source};
#[cfg(feature = "cli")]
pub use key_select::KeyArgs;
pub use rank::{RankedSeat, ranked_context_ids, ranked_seats, start_candidate};
pub use sftp::{CasFetch, CasResolver, ResolveSource, SftpClient, SftpError, default_cache_dir};
pub use share_server::{
    ShareArg, ShareHandler, ShareServerConfig, parse_share_arg, validate_unique_names,
};
pub use ssh::{
    HostKeyPolicy, HostKeyPolicyError, KeySource, SshClient, SshConfig, SshError,
    normalize_sha256_fingerprint, resolve_host_key_policy,
};
#[cfg(feature = "cli")]
pub use ssh::HostKeyArgs;
pub use subscriptions::{
    ConnectionStatus, ServerEvent, TurnCompletedStopReason, TurnOrigin,
    audio_events_client, block_events_channel, editor_events_channel, ledger_events_channel,
    turn_events_channel,
};
pub use midi_exchange::{
    MidiExchangeReceiver, MidiExchangeRequest, MidiExchangeSender, MidiExchangeSlot,
};

/// Connect to a server via SSH and return an RPC client
///
/// This is the main entry point for connecting to a kaijutsu server.
/// Must be called within a `tokio::task::LocalSet` context.
pub async fn connect_ssh(config: SshConfig) -> Result<RpcClient, ConnectError> {
    let mut ssh = SshClient::new(config);
    let rpc_channel = ssh.connect().await?;
    let rpc_stream = rpc_channel.into_stream();
    let mut client = RpcClient::new(rpc_stream).await?;
    // Retain the SSH session handle for clean disconnect and keepalive.
    // Without this, the Handle<ClientHandler> is dropped and no
    // SSH_MSG_DISCONNECT can be sent for graceful shutdown.
    client.retain_ssh_session(ssh);
    Ok(client)
}

/// Connect to a server via SSH (`kaijutsu-audio` subsystem only) and return an
/// audio-rig RPC client. Never opens `kaijutsu-ui`.
/// Must be called within a `tokio::task::LocalSet` context.
pub async fn connect_ssh_audio(config: SshConfig) -> Result<RpcClient, ConnectError> {
    let mut ssh = SshClient::new(config);
    let rpc_channel = ssh.connect_audio().await?;
    let rpc_stream = rpc_channel.into_stream();
    let mut client = RpcClient::new_audio(rpc_stream).await?;
    client.retain_ssh_session(ssh);
    Ok(client)
}

/// Connect to a server via Unix socket (for testing)
///
/// Must be called within a `tokio::task::LocalSet` context.
#[cfg(unix)]
pub async fn connect_unix(path: impl AsRef<std::path::Path>) -> Result<RpcClient, ConnectError> {
    use tokio::net::UnixStream;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    let stream = UnixStream::connect(path).await?;
    let client = RpcClient::from_stream(stream.compat()).await?;
    Ok(client)
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("SSH error: {0}")]
    Ssh(#[from] SshError),
    #[error("RPC error: {0}")]
    Rpc(#[from] RpcError),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}
