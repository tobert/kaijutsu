//! `PricesFs`: the read-only `/run/prices` view of the price tables.
//!
//! ```text
//! /run/prices/
//! ├── current.csv    # the price now in force for each model and tool
//! └── history.csv    # every price recorded, oldest first per target
//! ```
//!
//! Each read renders from `kernel.db`, so the text cannot drift from the rows
//! that price a turn. The columns are `crate::price_csv`'s. Prices change
//! through `kj price`, which checks authority; this view refuses writes.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::kernel_db::KernelDb;
use crate::vfs::{DirEntry, FileAttr, SetAttr, StatFs, VfsError, VfsOps, VfsResult};

const CURRENT: &str = "current.csv";
const HISTORY: &str = "history.csv";

#[derive(Clone, Copy)]
enum View {
    Current,
    History,
}

pub struct PricesFs {
    db: Arc<parking_lot::Mutex<KernelDb>>,
}

fn other(e: impl std::fmt::Display) -> VfsError {
    VfsError::Io(std::io::Error::other(e.to_string()))
}

impl PricesFs {
    pub fn new(db: Arc<parking_lot::Mutex<KernelDb>>) -> Self {
        Self { db }
    }

    /// The file `path` names, or `None` for the directory itself.
    fn resolve(path: &Path) -> VfsResult<Option<View>> {
        let mut names = Vec::new();
        for c in path.components() {
            match c {
                Component::Normal(s) => names.push(s.to_string_lossy()),
                Component::ParentDir => {
                    names.pop();
                }
                Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            }
        }
        match names.as_slice() {
            [] => Ok(None),
            [name] if name == CURRENT => Ok(Some(View::Current)),
            [name] if name == HISTORY => Ok(Some(View::History)),
            _ => Err(VfsError::not_found(names.join("/"))),
        }
    }

    /// The file's bytes and its generation. The generation counts the rows
    /// recorded and, for `current.csv`, those that have taken effect: rows are
    /// never deleted, so it rises on each insert and when a scheduled price
    /// comes into force.
    fn body(&self, view: View) -> VfsResult<(Vec<u8>, u64)> {
        let db = self.db.lock();
        let mut models = db.list_model_prices(None).map_err(other)?;
        let mut tools = db.list_tool_prices(None).map_err(other)?;
        drop(db);
        let mut generation = (models.len() + tools.len()) as u64;
        if let View::Current = view {
            let now = kaijutsu_types::now_millis() as i64;
            models.retain(|p| p.effective_from <= now);
            tools.retain(|p| p.effective_from <= now);
            generation += (models.len() + tools.len()) as u64;
            // Rows are ordered by target, then effective time, then insert:
            // the last of each target is the one in force.
            models.reverse();
            models.dedup_by(|a, b| a.provider == b.provider && a.model == b.model);
            models.reverse();
            tools.reverse();
            tools.dedup_by(|a, b| a.provider == b.provider && a.tool == b.tool);
            tools.reverse();
        }
        Ok((crate::price_csv::render(&models, &tools).map_err(other)?, generation))
    }
}

#[async_trait]
impl VfsOps for PricesFs {
    async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
        let Some(view) = Self::resolve(path)? else { return Ok(FileAttr::directory(0o555)) };
        let (body, generation) = self.body(view)?;
        let mut attr = FileAttr::file(body.len() as u64, 0o444);
        attr.generation = generation;
        Ok(attr)
    }

    async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
        match Self::resolve(path)? {
            None => Ok(vec![DirEntry::file(CURRENT), DirEntry::file(HISTORY)]),
            Some(_) => Err(VfsError::not_a_directory(path.display().to_string())),
        }
    }

    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        let body = self.read_all(path).await?;
        let start = (offset as usize).min(body.len());
        let end = start.saturating_add(size as usize).min(body.len());
        Ok(body[start..end].to_vec())
    }

    // The default sizes the read from an earlier `getattr`, which would cut
    // the text short when a price lands between the two.
    async fn read_all(&self, path: &Path) -> VfsResult<Vec<u8>> {
        match Self::resolve(path)? {
            Some(view) => Ok(self.body(view)?.0),
            None => Err(VfsError::is_a_directory("/".to_string())),
        }
    }

    async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
        Err(VfsError::NotASymlink(path.display().to_string()))
    }

    async fn write(&self, _path: &Path, _offset: u64, _data: &[u8]) -> VfsResult<u32> {
        Err(VfsError::ReadOnly)
    }

    async fn create(&self, _path: &Path, _mode: u32) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn mkdir(&self, _path: &Path, _mode: u32) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn unlink(&self, _path: &Path) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn rmdir(&self, _path: &Path) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn rename(&self, _from: &Path, _to: &Path) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn truncate(&self, _path: &Path, _size: u64) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn setattr(&self, _path: &Path, _attr: SetAttr) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn symlink(&self, _path: &Path, _target: &Path) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn link(&self, _oldpath: &Path, _newpath: &Path) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        Ok(StatFs::default())
    }

    async fn real_path(&self, _path: &Path) -> VfsResult<Option<PathBuf>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::NewToolPrice;

    fn fs() -> PricesFs {
        PricesFs::new(Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap())))
    }

    fn price(fs: &PricesFs, tool: &str, from: i64, per_call: i64) {
        fs.db
            .lock()
            .insert_tool_price(&NewToolPrice {
                provider: "anthropic".into(), tool: tool.into(), effective_from: from,
                per_call, source: String::new(), set_by: None,
            })
            .unwrap();
    }

    async fn text(fs: &PricesFs, name: &str) -> String {
        String::from_utf8(fs.read_all(Path::new(name)).await.unwrap()).unwrap()
    }

    /// `current.csv` holds the price in force, which is the latest effective
    /// time and not the latest insert, and leaves out one scheduled for later.
    #[tokio::test]
    async fn current_holds_what_is_in_force_and_history_holds_everything() {
        let fs = fs();
        price(&fs, "search", 100, 20_000);
        price(&fs, "search", 50, 10_000);
        price(&fs, "search", i64::MAX, 30_000);
        price(&fs, "fetch", 100, 40_000);
        let current = text(&fs, CURRENT).await;
        assert_eq!(current.lines().count(), 3, "header and one row each: {current}");
        assert!(current.contains("tool:search,usd,1,0.02,") && current.contains("tool:fetch,usd,1,0.04,"), "{current}");
        assert_eq!(text(&fs, HISTORY).await.lines().count(), 5);
    }

    /// The same rule for models, which are stored apart from tools.
    #[tokio::test]
    async fn current_holds_each_models_price_in_force() {
        let fs = fs();
        for (model, from, input) in [("m", 100, 2_000_000), ("m", 50, 1_000_000), ("m", i64::MAX, 3_000_000), ("n", 100, 4_000_000)] {
            fs.db
                .lock()
                .insert_model_price(&crate::kernel_db::NewModelPrice {
                    provider: "anthropic".into(), model: model.into(), effective_from: from, input, output: 0,
                    cache_read: None, cache_write_5m: None, cache_write_1h: None, source: String::new(), set_by: None,
                })
                .unwrap();
        }
        let current = text(&fs, CURRENT).await;
        assert_eq!(current.lines().count(), 5, "header, then input and output for each model: {current}");
        assert!(current.contains(",m,input,usd,1000000,2.00,") && current.contains(",n,input,usd,1000000,4.00,"), "{current}");
    }

    #[tokio::test]
    async fn an_insert_advances_both_generations_and_attr_matches_the_body() {
        let fs = fs();
        for name in [CURRENT, HISTORY] {
            let before = fs.getattr(Path::new(name)).await.unwrap().generation;
            price(&fs, "search", 1, 5);
            let attr = fs.getattr(Path::new(name)).await.unwrap();
            assert!(attr.generation > before, "{name}");
            assert_eq!(attr.size as usize, text(&fs, name).await.len(), "{name}");
        }
    }

    #[tokio::test]
    async fn the_view_refuses_writes_and_unknown_names() {
        let fs = fs();
        assert!(matches!(fs.write(Path::new(CURRENT), 0, b"x").await, Err(VfsError::ReadOnly)));
        assert!(matches!(fs.getattr(Path::new("nope.csv")).await, Err(VfsError::NotFound(_))));
        assert!(matches!(fs.read_all(Path::new("")).await, Err(VfsError::IsADirectory(_))));
        assert!(fs.read_only());
        assert!(fs.getattr(Path::new("x/../current.csv")).await.is_ok(), "`..` leaves the directory before it");
    }
}
