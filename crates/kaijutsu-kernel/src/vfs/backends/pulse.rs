//! `PulseFs`: the read-only `/run/pulse` operational weather view.
//!
//! ```text
//! /run/pulse/
//! └── weather.json   # latest SystemWeather snapshot (stale=true before first sample or past stale_after_ms)
//! ```
//!
//! Reads clone the latest in-memory [`crate::weather::WeatherStore`] snapshot
//! and evaluate staleness against the current wallclock — zero `KernelDb` locks
//! and zero disk I/O on the read path. Every write operation is refused with
//! [`VfsError::ReadOnly`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::segments;
use crate::vfs::{DirEntry, FileAttr, VfsError, VfsResult};
use crate::weather::WeatherStore;

const WEATHER_FILE: &str = "weather.json";

pub struct PulseFs {
    store: Arc<WeatherStore>,
}

impl PulseFs {
    pub fn new(store: Arc<WeatherStore>) -> Self {
        Self { store }
    }

    /// Resolve a mount-relative path: `None` for `/run/pulse`, `Some(())` for `weather.json`.
    fn resolve(path: &Path) -> VfsResult<Option<()>> {
        let names = segments(path);
        match names.as_slice() {
            [] => Ok(None),
            [name] if name == WEATHER_FILE => Ok(Some(())),
            _ => Err(VfsError::not_found(names.join("/"))),
        }
    }

    fn render(&self) -> VfsResult<(Vec<u8>, u64)> {
        let snap = self.store.snapshot_now();
        let mut bytes = serde_json::to_vec(&snap)
            .map_err(|e| VfsError::Io(std::io::Error::other(e.to_string())))?;
        bytes.push(b'\n');
        // Advance generation monotonically across cold (0,true -> 1) -> fresh (1,false -> 2)
        // -> stale (1,true -> 3) -> fresh (2,false -> 4) transitions.
        let generation = snap.sample_seq.saturating_mul(2).saturating_add(u64::from(snap.stale));
        Ok((bytes, generation))
    }
}

read_only_vfs!(PulseFs {
    async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
        let Some(()) = Self::resolve(path)? else {
            return Ok(FileAttr::directory(0o555));
        };
        let (body, generation) = self.render()?;
        let mut attr = FileAttr::file(body.len() as u64, 0o444);
        attr.generation = generation;
        Ok(attr)
    }

    async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
        match Self::resolve(path)? {
            None => Ok(vec![DirEntry::file(WEATHER_FILE)]),
            Some(()) => Err(VfsError::not_a_directory(path.display().to_string())),
        }
    }

    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        let body = self.read_all(path).await?;
        let start = (offset as usize).min(body.len());
        let end = start.saturating_add(size as usize).min(body.len());
        Ok(body[start..end].to_vec())
    }

    async fn read_all(&self, path: &Path) -> VfsResult<Vec<u8>> {
        match Self::resolve(path)? {
            Some(()) => Ok(self.render()?.0),
            None => Err(VfsError::is_a_directory("/".to_string())),
        }
    }

    async fn readlink(&self, path: &Path) -> VfsResult<PathBuf> {
        Err(VfsError::NotASymlink(path.display().to_string()))
    }
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::VfsOps;
    use crate::weather::SystemWeather;

    #[tokio::test]
    async fn cold_state_reports_stale_and_writes_are_refused() {
        let store = Arc::new(WeatherStore::default());
        let fs = PulseFs::new(store.clone());

        let entries = fs.readdir(Path::new("")).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, WEATHER_FILE);

        let raw = fs.read_all(Path::new(WEATHER_FILE)).await.unwrap();
        let parsed: SystemWeather = serde_json::from_slice(&raw).unwrap();
        assert!(parsed.stale);
        assert_eq!(parsed.sample_seq, 0);

        assert!(matches!(
            fs.write(Path::new(WEATHER_FILE), 0, b"{}").await,
            Err(VfsError::ReadOnly)
        ));
        assert!(matches!(
            fs.getattr(Path::new("unknown.json")).await,
            Err(VfsError::NotFound(_))
        ));
        assert!(fs.read_only());

        // Verify generation rises monotonically: cold -> fresh -> stale -> next fresh.
        let g_cold = fs.getattr(Path::new(WEATHER_FILE)).await.unwrap().generation;
        let now_ms = kaijutsu_types::now_millis();
        let mut fresh = SystemWeather::cold(5_000);
        fresh.sample_seq = 1;
        fresh.sampled_at_ms = now_ms;
        fresh.stale = false;
        store.publish(Arc::new(fresh));
        let g_fresh_1 = fs.getattr(Path::new(WEATHER_FILE)).await.unwrap().generation;
        assert!(g_fresh_1 > g_cold, "fresh sample must advance generation: {g_cold} -> {g_fresh_1}");

        let mut aged = SystemWeather::cold(5_000);
        aged.sample_seq = 1;
        aged.sampled_at_ms = now_ms.saturating_sub(10_000);
        aged.stale = false;
        store.publish(Arc::new(aged));
        let g_stale_1 = fs.getattr(Path::new(WEATHER_FILE)).await.unwrap().generation;
        assert!(g_stale_1 > g_fresh_1, "stale flip must advance generation: {g_fresh_1} -> {g_stale_1}");

        let mut fresh2 = SystemWeather::cold(5_000);
        fresh2.sample_seq = 2;
        fresh2.sampled_at_ms = now_ms;
        fresh2.stale = false;
        store.publish(Arc::new(fresh2));
        let g_fresh_2 = fs.getattr(Path::new(WEATHER_FILE)).await.unwrap().generation;
        assert!(g_fresh_2 > g_stale_1, "next fresh sample must advance generation: {g_stale_1} -> {g_fresh_2}");
    }
}
