//! VFS backends.
//!
//! Backends implement [`VfsOps`] for different storage types.

/// `VfsOps` for a read-only view: the block gives the methods that read, and
/// every write answers [`VfsError::ReadOnly`](crate::vfs::VfsError). The view
/// has no host path.
macro_rules! read_only_vfs {
    ($fs:ident { $($reads:item)* }) => {
        #[async_trait::async_trait]
        impl crate::vfs::VfsOps for $fs {
            $($reads)*

            async fn write(&self, _: &std::path::Path, _: u64, _: &[u8]) -> crate::vfs::VfsResult<u32> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn create(&self, _: &std::path::Path, _: u32) -> crate::vfs::VfsResult<crate::vfs::FileAttr> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn mkdir(&self, _: &std::path::Path, _: u32) -> crate::vfs::VfsResult<crate::vfs::FileAttr> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn unlink(&self, _: &std::path::Path) -> crate::vfs::VfsResult<()> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn rmdir(&self, _: &std::path::Path) -> crate::vfs::VfsResult<()> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn rename(&self, _: &std::path::Path, _: &std::path::Path) -> crate::vfs::VfsResult<()> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn truncate(&self, _: &std::path::Path, _: u64) -> crate::vfs::VfsResult<()> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn setattr(&self, _: &std::path::Path, _: crate::vfs::SetAttr) -> crate::vfs::VfsResult<crate::vfs::FileAttr> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn symlink(&self, _: &std::path::Path, _: &std::path::Path) -> crate::vfs::VfsResult<crate::vfs::FileAttr> {
                Err(crate::vfs::VfsError::ReadOnly)
            }
            async fn link(&self, _: &std::path::Path, _: &std::path::Path) -> crate::vfs::VfsResult<crate::vfs::FileAttr> {
                Err(crate::vfs::VfsError::ReadOnly)
            }

            fn read_only(&self) -> bool {
                true
            }

            async fn statfs(&self) -> crate::vfs::VfsResult<crate::vfs::StatFs> {
                Ok(crate::vfs::StatFs::default())
            }

            async fn real_path(&self, _: &std::path::Path) -> crate::vfs::VfsResult<Option<std::path::PathBuf>> {
                Ok(None)
            }
        }
    };
}

mod authority_guard;
mod cas;
#[cfg(test)]
pub(crate) mod faulty;
mod local;
mod memory;
mod prices;
mod pulse;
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
pub use pulse::PulseFs;
pub use roster::RosterFs;
pub use share::{ShareFs, ShareRegisterError, ShareRegistry, ShareRow, SHARE_OP_TIMEOUT};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{SetAttr, VfsError, VfsOps, VfsResult};

    /// Each read-only view refuses every way of changing it.
    #[tokio::test]
    async fn the_read_only_views_refuse_every_write() {
        let db = std::sync::Arc::new(parking_lot::Mutex::new(crate::kernel_db::KernelDb::temporary().unwrap()));
        let pool = tempfile::TempDir::new().unwrap();
        let views: [(&str, Box<dyn VfsOps>); 5] = [
            ("cas", Box::new(CasFs::new(std::sync::Arc::new(kaijutsu_cas::FileStore::at_path(pool.path()))))),
            ("prices", Box::new(PricesFs::new(db.clone()))),
            ("pulse", Box::new(PulseFs::new(std::sync::Arc::new(crate::weather::WeatherStore::default())))),
            ("roster", Box::new(RosterFs::new(std::sync::Arc::new(crate::roster::RosterStore::new(db))))),
            ("share", Box::new(ShareFs::new(std::sync::Arc::new(ShareRegistry::new())))),
        ];
        fn refused<T>(result: VfsResult<T>, what: &str) {
            assert!(matches!(result, Err(VfsError::ReadOnly)), "{what}");
        }
        let (a, b) = (Path::new("a"), Path::new("b"));
        for (name, view) in views {
            refused(view.write(a, 0, b"x").await, name);
            refused(view.write_all(a, b"x").await, name);
            refused(view.create(a, 0o644).await, name);
            refused(view.mkdir(a, 0o755).await, name);
            refused(view.unlink(a).await, name);
            refused(view.rmdir(a).await, name);
            refused(view.rename(a, b).await, name);
            refused(view.truncate(a, 0).await, name);
            refused(view.setattr(a, SetAttr::default()).await, name);
            refused(view.symlink(a, b).await, name);
            refused(view.link(a, b).await, name);
            assert!(view.read_only(), "{name}");
            assert!(view.real_path(a).await.unwrap().is_none(), "{name}");
        }
    }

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
