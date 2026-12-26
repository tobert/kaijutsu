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

use std::path::{Component, Path, PathBuf};

/// A mount-relative path with `.` and `..` resolved by name. `..` stops at
/// the mount root; `cas_object_at` depends on that.
fn clamp(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// The names of [`clamp`]ed `path`, for backends whose trees are named in UTF-8.
fn segments(path: &Path) -> Vec<String> {
    clamp(path).iter().map(|name| name.to_string_lossy().into_owned()).collect()
}

pub use authority_guard::AuthorityGuard;
pub use cas::{CasFs, object_at as cas_object_at};
pub use local::LocalBackend;
pub use memory::MemoryBackend;
pub use prices::PricesFs;
pub use roster::RosterFs;
pub use share::{ShareFs, ShareRegisterError, ShareRegistry, ShareRow, SHARE_OP_TIMEOUT};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_and_dotdot_resolve_and_stop_at_the_mount_root() {
        for (path, names) in [
            ("", &[][..]),
            ("/", &[]),
            ("..", &[]),
            ("/a//./b", &["a", "b"]),
            ("a/b/../c", &["a", "c"]),
            ("a/../../../b", &["b"]),
        ] {
            assert_eq!(segments(Path::new(path)), names, "{path}");
        }
    }
}
