//! VFS backends.
//!
//! Backends implement [`VfsOps`] for different storage types.

mod authority_guard;
mod cas;
#[cfg(test)]
pub(crate) mod faulty;
mod local;
mod memory;
mod prices;
mod roster;
mod share;

pub use authority_guard::AuthorityGuard;
pub use cas::{CasFs, object_at as cas_object_at};
pub use local::LocalBackend;
pub use memory::MemoryBackend;
pub use prices::PricesFs;
pub use roster::RosterFs;
pub use share::{ShareFs, ShareRegisterError, ShareRegistry, ShareRow, SHARE_OP_TIMEOUT};
