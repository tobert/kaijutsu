//! Kernel-owned file document cache, workspace guard, hashline anchors,
//! path canonicalization, and VFS walker for the MCP file tools.

pub mod cache;
pub mod guard;
pub mod hashline;
pub mod path;
pub mod vfs_walker;

pub use cache::{CacheReadError, FileDocumentCache};
pub use guard::WorkspaceGuard;
pub use vfs_walker::VfsWalkerAdapter;
