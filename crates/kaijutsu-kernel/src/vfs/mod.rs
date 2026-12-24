//! Virtual Filesystem abstraction.
//!
//! This module provides a path-based VFS designed for RPC exposure.
//! Key components:
//!
//! - [`VfsOps`] - Core trait for filesystem operations
//! - [`MountTable`] - Routes operations to backends based on path
//! - [`MemoryBackend`] - In-memory filesystem (for /scratch, testing)
//! - [`LocalBackend`] - Local filesystem access (with path security)
//!
//! ## Design Decisions
//!
//! - **Path-based, no inodes**: Operations use paths, not inode numbers.
//!   FUSE clients handle inode ↔ path mapping locally.
//! - **Explicit offset/size**: Read/write take offset and size for
//!   efficient RPC without handle state.
//! - **Longest-prefix routing**: MountTable routes to the most specific
//!   mount point that matches.

mod activity;
pub mod backends;
pub mod config_writes;
mod error;
mod mount;
mod ops;
pub mod pump;
mod types;

pub use activity::{ActivityCursor, ActivityDigest};
pub use backends::{
    AuthorityGuard, CasFs, cas_object_at, LocalBackend, MemoryBackend, PricesFs, RosterFs, SHARE_OP_TIMEOUT, ShareFs, ShareRegisterError,
    ShareRegistry, ShareRow,
};
pub use config_writes::{CONFIG_WRITES_FILE, ConfigWrites, Reach, ScopedVfs};
pub use error::{ConfigReadOnly, MountRow, ReadOnlyMount, VfsError, VfsResult};
pub use mount::{
    MountInfo, MountTable, SNAPSHOT_MAX_DEPTH, SNAPSHOT_MAX_ENTRIES, BASELINE_GENERATION,
};
pub use ops::{FilePreimage, STREAM_CHUNK_SIZE, VfsOps};
pub use pump::{CasSink, PumpError, PumpOutcome, PumpSink, SinkError, VfsSink, pump as pump_stream};
pub use types::{
    DirEntry, FileAttr, FileType, MountKind, OpenFlags, SetAttr, SnapshotNode, SnapshotResult, StatFs,
};
