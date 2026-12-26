//! Kaijutsu server library
//!
//! SSH + Cap'n Proto server for kaijutsu.

pub mod auth_db;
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
pub mod migrate_keyring;
pub mod offline;
pub mod pair_qr;
pub mod rpc;
pub mod sftp;
pub mod share;
pub mod ssh;

// Generated Cap'n Proto code
pub mod kaijutsu_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaijutsu_capnp.rs"));
}

pub mod kaishd_capnp {
    include!(concat!(env!("OUT_DIR"), "/kaishd_capnp.rs"));
}

pub use auth_db::{AgentEnrollment, AuthDb, EnrollRefusal, EnrollRefusalOrDb, KeyRole, SshKeyRecord};
pub use kaishd::kaishd_reader_options;
pub use kaijutsu_kernel::runtime::docs_filesystem::KaijutsuFilesystem;
pub use kaijutsu_kernel::runtime::embedded_kaish::EmbeddedKaish;
pub use kaijutsu_kernel::runtime::kaish_backend::KaijutsuBackend;
pub use kaijutsu_kernel::runtime::mount_backend::MountBackend;
pub use kaijutsu_kernel::{ContextHandle, DriftError, DriftRouter, StagedDrift};
pub use rpc::{ConnectionState, ServerRegistry, SharedKernel, SharedKernelState, WorldImpl};
pub use ssh::{KeySource, SshServer, SshServerConfig};
