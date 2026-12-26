//! Flat cgroup v2 (`service/` + `exec/`) setup, limit application, telemetry reads,
//! and pre-spawn `exec/cgroup.procs` opening.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::parse::{
    RawCgroupFiles, build_cgroup_stats, parse_available_controllers, parse_cgroup_procs,
    resolve_anchor_path,
};
use crate::{CgroupStats, ExecLimits};

pub(crate) const SERVICE_DIR: &str = "service";
pub(crate) const EXEC_DIR: &str = "exec";

/// Validated flat cgroup v2 layout under an exclusive delegated anchor.
#[derive(Debug, Clone)]
pub(crate) struct CgroupLayout {
    pub(crate) anchor: PathBuf,
    pub(crate) controllers: Vec<String>,
}

impl CgroupLayout {
    pub(crate) fn service_dir(&self) -> PathBuf {
        self.anchor.join(SERVICE_DIR)
    }

    pub(crate) fn exec_dir(&self) -> PathBuf {
        self.anchor.join(EXEC_DIR)
    }

    pub(crate) fn exec_procs_path(&self) -> PathBuf {
        self.exec_dir().join("cgroup.procs")
    }
}

/// Discover the current process's cgroup v2 anchor path from `/proc/self/*`.
pub(crate) fn discover_anchor_from_proc() -> Result<PathBuf> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")
        .context("failed to read /proc/self/mountinfo")?;
    let proc_cgroup = fs::read_to_string("/proc/self/cgroup")
        .context("failed to read /proc/self/cgroup")?;
    resolve_anchor_path(&mountinfo, &proc_cgroup)
}

/// Validate `limits` before touching cgroupfs.
pub(crate) fn validate_limits(limits: &ExecLimits) -> Result<()> {
    if !(1..=10_000).contains(&limits.service_cpu_weight) {
        bail!(
            "service_cpu_weight must be in 1..=10000, got {}",
            limits.service_cpu_weight
        );
    }
    if !(1..=10_000).contains(&limits.exec_cpu_weight) {
        bail!(
            "exec_cpu_weight must be in 1..=10000, got {}",
            limits.exec_cpu_weight
        );
    }
    Ok(())
}

/// Set up the flat `<anchor>/service/` + `<anchor>/exec/` layout.
///
/// Order of operations enforces Linux cgroup v2's no-internal-processes rule:
/// 1. Check anchor is a writable directory with writable `cgroup.subtree_control`.
/// 2. Check `<anchor>/cgroup.controllers` exposes at least one Wave 1 controller.
/// 3. Check `<anchor>/cgroup.procs` contains only `self_pid` (no peer processes).
/// 4. Prune empty stale subdirectories other than `service` and `exec`.
/// 5. Create `service/` and `exec/` (tolerating `EEXIST` on restart).
/// 6. Move `self_pid` into `service/cgroup.procs`.
/// 7. Enable available controllers (`+cpu +memory +io +pids`) on `<anchor>/cgroup.subtree_control`.
/// 8. Apply resource limits to `service/` and `exec/`, probing optional files cleanly.
pub(crate) fn setup_at_anchor(
    anchor: &Path,
    self_pid: u32,
    limits: &ExecLimits,
) -> Result<CgroupLayout> {
    setup_at_anchor_with_observer(anchor, self_pid, limits, |_| {})
}

pub(crate) fn setup_at_anchor_with_observer<F>(
    anchor: &Path,
    self_pid: u32,
    limits: &ExecLimits,
    mut observe: F,
) -> Result<CgroupLayout>
where
    F: FnMut(&'static str),
{
    validate_limits(limits)?;

    if !anchor.is_dir() {
        bail!("cgroup anchor does not exist or is not a directory: {}", anchor.display());
    }
    verify_anchor_writable(anchor)?;

    let controllers_path = anchor.join("cgroup.controllers");
    let controllers_raw = fs::read_to_string(&controllers_path)
        .with_context(|| format!("failed to read {}", controllers_path.display()))?;
    let available = parse_available_controllers(&controllers_raw);
    if available.is_empty() {
        bail!(
            "no delegatable Wave 1 controllers (cpu, memory, io, pids) in {}",
            controllers_path.display()
        );
    }

    let anchor_procs_path = anchor.join("cgroup.procs");
    let anchor_procs_raw = fs::read_to_string(&anchor_procs_path)
        .with_context(|| format!("failed to read {}", anchor_procs_path.display()))?;
    let pids = parse_cgroup_procs(&anchor_procs_raw)
        .with_context(|| format!("failed to parse {}", anchor_procs_path.display()))?;
    let peers: Vec<u32> = pids.iter().copied().filter(|pid| *pid != self_pid).collect();
    if !peers.is_empty() {
        bail!(
            "cgroup anchor {} is not exclusive: found peer pid(s) {peers:?} alongside self {self_pid}",
            anchor.display()
        );
    }
    if !pids.contains(&self_pid) {
        bail!(
            "cgroup anchor {} does not contain self pid {self_pid} in cgroup.procs",
            anchor.display()
        );
    }

    prune_empty_stale_subdirs(anchor);

    let service_dir = anchor.join(SERVICE_DIR);
    let exec_dir = anchor.join(EXEC_DIR);
    create_dir_allow_exists(&service_dir)?;
    create_dir_allow_exists(&exec_dir)?;

    // Move self out of the anchor BEFORE enabling subtree_control (no-internal-processes rule).
    let service_procs = service_dir.join("cgroup.procs");
    write_cgroup_file(&service_procs, &format!("{self_pid}\n"))
        .with_context(|| format!("failed to move self pid {self_pid} into {}", service_procs.display()))?;
    observe("moved_self_to_service");

    let subtree_control = anchor.join("cgroup.subtree_control");
    let enabled = match enable_subtree_controllers(&subtree_control, &available) {
        Ok(enabled) => enabled,
        Err(err) => {
            // Best-effort rollback so Auto degradation doesn't strand self if subtree setup failed.
            let _ = write_cgroup_file(&anchor_procs_path, &format!("{self_pid}\n"));
            return Err(err);
        }
    };
    observe("enabled_subtree_control");

    apply_limits(&service_dir, &exec_dir, &enabled, limits)?;
    observe("applied_limits");

    Ok(CgroupLayout {
        anchor: anchor.to_path_buf(),
        controllers: enabled,
    })
}

#[cfg(unix)]
fn verify_anchor_writable(anchor: &Path) -> Result<()> {
    use rustix::fs::{Access, access};

    access(anchor, Access::WRITE_OK | Access::EXEC_OK)
        .with_context(|| format!("cgroup anchor directory is not writable: {}", anchor.display()))?;
    let subtree = anchor.join("cgroup.subtree_control");
    access(&subtree, Access::WRITE_OK)
        .with_context(|| format!("cgroup subtree_control is not writable: {}", subtree.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn verify_anchor_writable(anchor: &Path) -> Result<()> {
    let meta = fs::metadata(anchor)
        .with_context(|| format!("failed to stat {}", anchor.display()))?;
    if meta.permissions().readonly() {
        bail!("cgroup anchor directory is read-only: {}", anchor.display());
    }
    Ok(())
}

fn create_dir_allow_exists(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            if !path.is_dir() {
                bail!("expected directory at {}, found non-directory", path.display());
            }
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("failed to create directory {}", path.display())),
    }
}

fn prune_empty_stale_subdirs(anchor: &Path) {
    let Ok(entries) = fs::read_dir(anchor) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == SERVICE_DIR || name == EXEC_DIR {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let procs_empty = match fs::read_to_string(path.join("cgroup.procs")) {
            Ok(s) => s.trim().is_empty(),
            Err(err) if err.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if !procs_empty {
            tracing::warn!(
                path = %path.display(),
                "leaving non-empty stale cgroup subdirectory untouched"
            );
            continue;
        }
        match fs::remove_dir(&path) {
            Ok(()) => {
                tracing::debug!(path = %path.display(), "pruned empty stale cgroup subdirectory");
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to prune stale cgroup subdirectory"
                );
            }
        }
    }
}

fn enable_subtree_controllers(subtree_control: &Path, available: &[String]) -> Result<Vec<String>> {
    let batch = available
        .iter()
        .map(|ctrl| format!("+{ctrl}"))
        .collect::<Vec<_>>()
        .join(" ");
    match write_cgroup_file(subtree_control, &format!("{batch}\n")) {
        Ok(()) => Ok(available.to_vec()),
        Err(batch_err) => {
            // If batch fails with EBUSY/EACCES/EROFS, fail loudly immediately.
            if matches!(
                batch_err.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem | ErrorKind::ResourceBusy
            ) {
                return Err(batch_err).with_context(|| {
                    format!(
                        "failed to enable controllers ({batch}) on {}",
                        subtree_control.display()
                    )
                });
            }
            // Otherwise retry individually so an unsupported optional controller (e.g. io)
            // does not block the remaining delegated controllers.
            let mut enabled = Vec::new();
            let mut errors = Vec::new();
            for ctrl in available {
                match write_cgroup_file(subtree_control, &format!("+{ctrl}\n")) {
                    Ok(()) => enabled.push(ctrl.clone()),
                    Err(err) => {
                        tracing::debug!(
                            controller = %ctrl,
                            path = %subtree_control.display(),
                            error = %err,
                            "skipping controller that failed to enable on subtree_control"
                        );
                        errors.push(format!("{ctrl}: {err}"));
                    }
                }
            }
            if enabled.is_empty() {
                bail!(
                    "failed to enable any controller on {}: batch error ({batch_err}); individual errors ({})",
                    subtree_control.display(),
                    errors.join(", ")
                );
            }
            Ok(enabled)
        }
    }
}

pub(crate) fn apply_limits(
    service_dir: &Path,
    exec_dir: &Path,
    enabled_controllers: &[String],
    limits: &ExecLimits,
) -> Result<()> {
    let has = |name: &str| enabled_controllers.iter().any(|c| c == name);

    if has("cpu") {
        let svc_weight = service_dir.join("cpu.weight");
        write_cgroup_file(&svc_weight, &format!("{}\n", limits.service_cpu_weight))
            .with_context(|| format!("failed to write {}", svc_weight.display()))?;
        let exec_weight = exec_dir.join("cpu.weight");
        write_cgroup_file(&exec_weight, &format!("{}\n", limits.exec_cpu_weight))
            .with_context(|| format!("failed to write {}", exec_weight.display()))?;
    }

    if has("memory") {
        if let Some(low) = limits.service_memory_low_bytes {
            let path = service_dir.join("memory.low");
            write_cgroup_file(&path, &format!("{low}\n"))
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        if let Some(high) = limits.exec_memory_high_bytes {
            let path = exec_dir.join("memory.high");
            write_cgroup_file(&path, &format!("{high}\n"))
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        if let Some(max) = limits.exec_memory_max_bytes {
            let path = exec_dir.join("memory.max");
            write_cgroup_file(&path, &format!("{max}\n"))
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        let swap_max_present = probe_optional_file(&exec_dir.join("memory.swap.max"));
        tracing::debug!(present = swap_max_present, "probed exec/memory.swap.max");
    }

    if has("io") {
        let io_weight_present = probe_optional_file(&exec_dir.join("io.weight"));
        tracing::debug!(present = io_weight_present, "probed exec/io.weight");
    }

    if has("pids")
        && let Some(pids_max) = limits.exec_pids_max
    {
        let path = exec_dir.join("pids.max");
        write_cgroup_file(&path, &format!("{pids_max}\n"))
            .with_context(|| format!("failed to write {}", path.display()))?;
    }

    Ok(())
}

/// Probe whether an optional cgroup v2 control file exists.
pub(crate) fn probe_optional_file(path: &Path) -> bool {
    path.exists()
}

/// Write an optional cgroup v2 control file, returning `Ok(false)` when absent or unsupported.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_optional_cgroup_file(path: &Path, value: &str) -> Result<bool> {
    match write_cgroup_file(path, value) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to write optional {}", path.display())),
    }
}

pub(crate) fn write_cgroup_file(path: &Path, content: &str) -> std::io::Result<()> {
    fs::write(path, content.as_bytes())
}

/// Read `CgroupStats` from one leaf cgroup directory, leaving missing files as `None`.
pub(crate) fn read_cgroup_stats(dir: &Path) -> CgroupStats {
    let read = |name: &str| fs::read_to_string(dir.join(name)).ok();
    let cpu_stat = read("cpu.stat");
    let memory_current = read("memory.current");
    let memory_peak = read("memory.peak");
    let memory_events = read("memory.events");
    let io_stat = read("io.stat");
    let pids_current = read("pids.current");
    let pids_peak = read("pids.peak");
    let cpu_pressure = read("cpu.pressure");
    let memory_pressure = read("memory.pressure");
    let io_pressure = read("io.pressure");

    build_cgroup_stats(RawCgroupFiles {
        cpu_stat: cpu_stat.as_deref(),
        memory_current: memory_current.as_deref(),
        memory_peak: memory_peak.as_deref(),
        memory_events: memory_events.as_deref(),
        io_stat: io_stat.as_deref(),
        pids_current: pids_current.as_deref(),
        pids_peak: pids_peak.as_deref(),
        cpu_pressure: cpu_pressure.as_deref(),
        memory_pressure: memory_pressure.as_deref(),
        io_pressure: io_pressure.as_deref(),
    })
}

/// Open `cgroup.procs` with `O_WRONLY | O_CLOEXEC` for pre-exec migration.
#[cfg(target_os = "linux")]
pub(crate) fn open_exec_procs_fd(path: &Path) -> Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open};

    open(path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty()).with_context(|| {
        format!(
            "failed to open {} for pre-exec cgroup placement (refusing unconfined fallback)",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn make_fake_anchor(temp: &tempfile::TempDir, controllers: &str, procs: &str) -> PathBuf {
        let anchor = temp.path().join("anchor.scope");
        fs::create_dir_all(&anchor).unwrap();
        fs::write(anchor.join("cgroup.controllers"), controllers).unwrap();
        fs::write(anchor.join("cgroup.subtree_control"), "").unwrap();
        fs::write(anchor.join("cgroup.procs"), procs).unwrap();
        anchor
    }

    #[test]
    fn rejects_anchor_with_peer_pids() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory io pids\n", "1\n42\n");
        let err = setup_at_anchor(&anchor, 42, &ExecLimits::default()).unwrap_err();
        assert!(err.to_string().contains("peer pid(s) [1]"), "got: {err}");
        assert!(!anchor.join(SERVICE_DIR).exists());
        assert!(!anchor.join(EXEC_DIR).exists());
    }

    #[test]
    fn rejects_anchor_without_self_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory\n", "");
        let err = setup_at_anchor(&anchor, 42, &ExecLimits::default()).unwrap_err();
        assert!(err.to_string().contains("does not contain self pid 42"), "got: {err}");
    }

    #[test]
    fn rejects_anchor_with_no_supported_controllers() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpuset rdma\n", "42\n");
        let err = setup_at_anchor(&anchor, 42, &ExecLimits::default()).unwrap_err();
        assert!(err.to_string().contains("no delegatable Wave 1 controllers"), "got: {err}");
    }

    #[test]
    fn migrates_self_before_enabling_subtree_control_and_applies_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory io pids\n", "42\n");

        // On real cgroupfs (kernfs), rmdir succeeds on an empty cgroup despite virtual control files.
        // In a regular TempDir, an empty directory represents a prunable empty stale leaf.
        let stale_empty = anchor.join("stale-empty");
        fs::create_dir(&stale_empty).unwrap();

        let stale_busy = anchor.join("stale-busy");
        fs::create_dir(&stale_busy).unwrap();
        fs::write(stale_busy.join("cgroup.procs"), "999\n").unwrap();

        let events = RefCell::new(Vec::new());
        let limits = ExecLimits {
            service_cpu_weight: 250,
            service_memory_low_bytes: Some(1_048_576),
            exec_cpu_weight: 40,
            exec_memory_high_bytes: Some(8_388_608),
            exec_memory_max_bytes: Some(16_777_216),
            exec_pids_max: Some(1024),
            exec_nice_delta: 7,
            max_concurrent_launches: 16,
        };

        let layout = setup_at_anchor_with_observer(&anchor, 42, &limits, |step| {
            events.borrow_mut().push(step);
        })
        .unwrap();

        assert_eq!(
            *events.borrow(),
            vec!["moved_self_to_service", "enabled_subtree_control", "applied_limits"]
        );
        assert_eq!(layout.controllers, vec!["cpu", "memory", "io", "pids"]);
        assert!(!stale_empty.exists());
        assert!(stale_busy.exists());
        assert_eq!(fs::read_to_string(anchor.join("service/cgroup.procs")).unwrap(), "42\n");
        assert_eq!(
            fs::read_to_string(anchor.join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory +io +pids\n"
        );
        assert_eq!(fs::read_to_string(anchor.join("service/cpu.weight")).unwrap(), "250\n");
        assert_eq!(fs::read_to_string(anchor.join("service/memory.low")).unwrap(), "1048576\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/cpu.weight")).unwrap(), "40\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/memory.high")).unwrap(), "8388608\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/memory.max")).unwrap(), "16777216\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/pids.max")).unwrap(), "1024\n");
    }

    #[test]
    fn handles_existing_service_and_exec_dirs_on_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory pids\n", "77\n");
        fs::create_dir(anchor.join(SERVICE_DIR)).unwrap();
        fs::create_dir(anchor.join(EXEC_DIR)).unwrap();

        let layout = setup_at_anchor(&anchor, 77, &ExecLimits::default()).unwrap();
        assert_eq!(layout.controllers, vec!["cpu", "memory", "pids"]);
        assert_eq!(fs::read_to_string(anchor.join("service/cgroup.procs")).unwrap(), "77\n");
        assert_eq!(fs::read_to_string(anchor.join("service/cpu.weight")).unwrap(), "200\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/cpu.weight")).unwrap(), "50\n");
        assert_eq!(fs::read_to_string(anchor.join("exec/pids.max")).unwrap(), "4096\n");
    }

    #[test]
    fn validates_cpu_weight_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu\n", "42\n");
        let limits = ExecLimits {
            exec_cpu_weight: 0,
            ..ExecLimits::default()
        };
        assert!(setup_at_anchor(&anchor, 42, &limits).is_err());
    }

    #[test]
    fn write_optional_file_returns_false_when_missing_in_nonexistent_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-dir").join("memory.swap.max");
        assert!(!write_optional_cgroup_file(&missing, "0\n").unwrap());
    }

    #[test]
    fn reads_leaf_stats_from_fake_cgroup_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let leaf = tmp.path().join("exec");
        fs::create_dir(&leaf).unwrap();
        fs::write(leaf.join("cpu.stat"), "usage_usec 500\nnr_throttled 2\nthrottled_usec 80\n").unwrap();
        fs::write(leaf.join("memory.current"), "2048\n").unwrap();
        fs::write(leaf.join("memory.events"), "oom_kill 3\n").unwrap();
        fs::write(leaf.join("pids.current"), "5\n").unwrap();
        fs::write(leaf.join("memory.pressure"), "some avg10=2.50 avg60=1.00 total=10\n").unwrap();

        let stats = read_cgroup_stats(&leaf);
        assert_eq!(stats.cpu_usage_usec, Some(500));
        assert_eq!(stats.cpu_nr_throttled, Some(2));
        assert_eq!(stats.cpu_throttled_usec, Some(80));
        assert_eq!(stats.memory_current, Some(2048));
        assert_eq!(stats.memory_peak, None);
        assert_eq!(stats.memory_oom_kills, Some(3));
        assert_eq!(stats.pids_current, Some(5));
        assert_eq!(stats.pids_peak, None);
        assert_eq!(stats.psi_memory_some_avg10, Some(2.5));
        assert_eq!(stats.psi_cpu_some_avg10, None);
    }
}
