//! Kaijutsu server library
//!
//! SSH + Cap'n Proto server for kaijutsu.

pub mod auth_db;
pub mod authority_cli;
pub mod beat;
pub mod bootstrap;
pub mod clock;
pub mod config_mounts;
pub mod constants;
pub mod context_feed;
pub mod init;
mod kaishd;
mod console_assist_wire;
mod ledger_wire;
pub mod offline;
pub mod pair_qr;
pub mod rpc;
pub mod rpc_admission;
pub mod sftp;
pub mod share;
pub mod ssh;

pub use kaijutsu_wire::{
    audio_capnp, common_capnp, console_capnp, control_capnp, kaishd_capnp, ui_capnp, video_capnp,
    xr_capnp,
};

pub use auth_db::{AgentEnrollment, AuthDb, EnrollRefusal, EnrollRefusalOrDb, KeyRole, SshKeyRecord};
pub use kaishd::kaishd_reader_options;
pub use kaijutsu_kernel::runtime::docs_filesystem::KaijutsuFilesystem;
pub use kaijutsu_kernel::runtime::embedded_kaish::EmbeddedKaish;
pub use kaijutsu_kernel::runtime::kaish_backend::KaijutsuBackend;
pub use kaijutsu_kernel::runtime::mount_backend::MountBackend;
pub use kaijutsu_kernel::{ContextHandle, DriftError, DriftRouter, StagedDrift};
pub use rpc::{
    AudioWorldImpl, ConnectionState, ConsoleWorldImpl, ControlWorldImpl, ServerRegistry,
    SharedKernel, SharedKernelState, UiWorldImpl, VideoWorldImpl,
};
pub use ssh::{KeySource, SshServer, SshServerConfig};
