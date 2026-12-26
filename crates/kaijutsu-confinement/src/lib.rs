//! Process confinement and resource telemetry for Kaijutsu child execution.
//!
//! Implements the flat Wave 1 cgroup v2 layout (`<anchor>/service/` + `<anchor>/exec/`)
//! on Linux when an exclusive delegated anchor is available, with a best-effort Unix
//! `nice` fallback (`ProcessPriority`) elsewhere. Same-UID cgroups provide resource
//! control for cooperative workloads, not an adversarial security sandbox.

mod cgroup;
mod parse;

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use cgroup::CgroupLayout;

/// Startup confinement mode.
///
/// `Auto` degrades once at startup to [`BackendKind::ProcessPriority`] if no exclusive
/// delegated cgroup v2 anchor is available. Once [`BackendKind::CgroupV2`] is active,
/// per-launch placement errors always fail loudly rather than falling back unconfined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfinementMode {
    #[default]
    Auto,
    Required,
}

/// Resource limits for the flat `service/` + `exec/` layout and launch admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecLimits {
    /// `cpu.weight` for the server/daemon `service/` leaf (`1..=10000`).
    pub service_cpu_weight: u16,
    /// Optional `memory.low` (bytes) for best-effort reclaim protection of `service/`.
    pub service_memory_low_bytes: Option<u64>,
    /// `cpu.weight` for the child `exec/` leaf (`1..=10000`).
    pub exec_cpu_weight: u16,
    /// Optional `memory.high` (bytes) throttling threshold for `exec/`.
    pub exec_memory_high_bytes: Option<u64>,
    /// Optional `memory.max` (bytes) ceiling for `exec/`. Size below unit `MemoryMax`.
    pub exec_memory_max_bytes: Option<u64>,
    /// Optional `pids.max` ceiling for descendants inside `exec/`.
    pub exec_pids_max: Option<u64>,
    /// Nice delta added to the current process's nice value (clamped to `[self_nice, 19]`).
    pub exec_nice_delta: i32,
    /// Software bound on concurrent external launches above `pre_exec` migration.
    pub max_concurrent_launches: usize,
}

impl Default for ExecLimits {
    fn default() -> Self {
        Self {
            service_cpu_weight: 200,
            service_memory_low_bytes: None,
            exec_cpu_weight: 50,
            exec_memory_high_bytes: None,
            exec_memory_max_bytes: None,
            exec_pids_max: Some(4096),
            exec_nice_delta: 5,
            max_concurrent_launches: 32,
        }
    }
}

/// Active confinement backend selected at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendKind {
    CgroupV2,
    ProcessPriority,
}

/// Summary of the selected backend and its cgroup anchor state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendStatus {
    pub kind: BackendKind,
    pub degraded_reason: Option<String>,
    pub anchor_path: Option<String>,
    pub controllers: Vec<String>,
}

/// OS-accounted counters read from one cgroup v2 leaf directory.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CgroupStats {
    pub cpu_usage_usec: Option<u64>,
    pub cpu_throttled_usec: Option<u64>,
    pub cpu_nr_throttled: Option<u64>,
    pub memory_current: Option<u64>,
    pub memory_peak: Option<u64>,
    pub memory_oom_kills: Option<u64>,
    pub io_rbytes: Option<u64>,
    pub io_wbytes: Option<u64>,
    pub pids_current: Option<u64>,
    pub pids_peak: Option<u64>,
    pub psi_cpu_some_avg10: Option<f64>,
    pub psi_memory_some_avg10: Option<f64>,
    pub psi_io_some_avg10: Option<f64>,
}

/// Point-in-time confinement status and `service/` vs `exec/` telemetry snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfinementTelemetry {
    pub status: BackendStatus,
    pub service: Option<CgroupStats>,
    pub exec: Option<CgroupStats>,
}

/// Pre-validated launch parameters handed to the child spawner before `fork`.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    #[cfg(target_os = "linux")]
    pub cgroup_procs_fd: Option<Arc<std::os::fd::OwnedFd>>,
    #[cfg(unix)]
    pub nice: Option<i32>,
    pub concurrency_limit: Arc<Semaphore>,
}

/// Shared handle owning the startup confinement decision and concurrency limiter.
#[derive(Clone, Debug)]
pub struct ConfinementHandle {
    status: BackendStatus,
    layout: Option<CgroupLayout>,
    limits: ExecLimits,
    concurrency_limit: Arc<Semaphore>,
    noop: bool,
}

impl ConfinementHandle {
    /// Discover and initialize confinement once at process startup.
    pub fn init(mode: ConfinementMode, limits: ExecLimits) -> Result<Self> {
        let attempt = try_init_cgroup_v2(&limits);
        Self::from_init_attempt(mode, limits, attempt)
    }

    fn from_init_attempt(
        mode: ConfinementMode,
        limits: ExecLimits,
        attempt: Result<CgroupLayout>,
    ) -> Result<Self> {
        let concurrency_limit = Arc::new(Semaphore::new(limits.max_concurrent_launches));
        match attempt {
            Ok(layout) => {
                let status = BackendStatus {
                    kind: BackendKind::CgroupV2,
                    degraded_reason: None,
                    anchor_path: Some(layout.anchor.display().to_string()),
                    controllers: layout.controllers.clone(),
                };
                tracing::info!(
                    backend = ?status.kind,
                    anchor = ?status.anchor_path,
                    controllers = ?status.controllers,
                    "initialized process confinement"
                );
                Ok(Self {
                    status,
                    layout: Some(layout),
                    limits,
                    concurrency_limit,
                    noop: false,
                })
            }
            Err(err) => match mode {
                ConfinementMode::Required => Err(err),
                ConfinementMode::Auto => {
                    let reason = format!("{err:#}");
                    tracing::warn!(
                        backend = ?BackendKind::ProcessPriority,
                        reason = %reason,
                        "cgroup v2 confinement unavailable; degrading once at startup to process priority fallback"
                    );
                    Ok(Self {
                        status: BackendStatus {
                            kind: BackendKind::ProcessPriority,
                            degraded_reason: Some(reason),
                            anchor_path: None,
                            controllers: Vec::new(),
                        },
                        layout: None,
                        limits,
                        concurrency_limit,
                        noop: false,
                    })
                }
            },
        }
    }

    /// Return a no-op handle for tests that do not need cgroup or nice manipulation.
    pub fn noop_for_tests() -> Self {
        let limits = ExecLimits::default();
        let concurrency_limit = Arc::new(Semaphore::new(limits.max_concurrent_launches));
        Self {
            status: BackendStatus {
                kind: BackendKind::ProcessPriority,
                degraded_reason: Some("noop for tests".to_string()),
                anchor_path: None,
                controllers: Vec::new(),
            },
            layout: None,
            limits,
            concurrency_limit,
            noop: true,
        }
    }

    /// Return the backend selected at startup.
    pub fn backend_status(&self) -> &BackendStatus {
        &self.status
    }

    /// Prepare a child launch before `fork`.
    ///
    /// On Linux with [`BackendKind::CgroupV2`], this opens and validates `exec/cgroup.procs`
    /// with `O_WRONLY | O_CLOEXEC`. Any error fails the launch loudly without falling back
    /// to unconfined execution.
    pub fn prepare_launch(&self) -> Result<LaunchSpec> {
        #[cfg(target_os = "linux")]
        let cgroup_procs_fd = match (&self.status.kind, &self.layout) {
            (BackendKind::CgroupV2, Some(layout)) => {
                let fd = cgroup::open_exec_procs_fd(&layout.exec_procs_path())?;
                Some(Arc::new(fd))
            }
            (BackendKind::CgroupV2, None) => {
                anyhow::bail!("cgroup v2 backend active without anchor layout");
            }
            (BackendKind::ProcessPriority, _) => None,
        };

        #[cfg(unix)]
        let nice = if self.noop {
            None
        } else {
            current_nice().map(|self_nice| parse::compute_clamped_nice(self_nice, self.limits.exec_nice_delta))
        };

        Ok(LaunchSpec {
            #[cfg(target_os = "linux")]
            cgroup_procs_fd,
            #[cfg(unix)]
            nice,
            concurrency_limit: self.concurrency_limit.clone(),
        })
    }

    /// Read a point-in-time telemetry snapshot for `service/` and `exec/`.
    pub fn snapshot_telemetry(&self) -> ConfinementTelemetry {
        let (service, exec) = match &self.layout {
            Some(layout) => (
                Some(cgroup::read_cgroup_stats(&layout.service_dir())),
                Some(cgroup::read_cgroup_stats(&layout.exec_dir())),
            ),
            None => (None, None),
        };
        ConfinementTelemetry {
            status: self.status.clone(),
            service,
            exec,
        }
    }

    /// Construct a handle bound directly to an existing anchor path (used by tests).
    #[cfg(test)]
    pub(crate) fn init_at_anchor(
        mode: ConfinementMode,
        limits: ExecLimits,
        anchor: &Path,
        self_pid: u32,
    ) -> Result<Self> {
        let attempt = cgroup::setup_at_anchor(anchor, self_pid, &limits);
        Self::from_init_attempt(mode, limits, attempt)
    }
}

#[cfg(target_os = "linux")]
fn try_init_cgroup_v2(limits: &ExecLimits) -> Result<CgroupLayout> {
    let anchor = cgroup::discover_anchor_from_proc()?;
    cgroup::setup_at_anchor(&anchor, std::process::id(), limits)
}

#[cfg(not(target_os = "linux"))]
fn try_init_cgroup_v2(limits: &ExecLimits) -> Result<CgroupLayout> {
    cgroup::validate_limits(limits)?;
    anyhow::bail!("cgroup v2 confinement is only supported on Linux")
}

#[cfg(unix)]
fn current_nice() -> Option<i32> {
    match rustix::process::getpriority_process(None) {
        Ok(val) => Some(val),
        Err(err) => {
            tracing::debug!(error = %err, "failed to read current process nice value");
            None
        }
    }
}

/// Ensure `ConfinementHandle` doesn't leave unused `Path` import warning on non-test builds.
#[allow(dead_code)]
fn _path_ref(_: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_fake_anchor(temp: &tempfile::TempDir, controllers: &str, procs: &str) -> std::path::PathBuf {
        let anchor = temp.path().join("anchor.scope");
        fs::create_dir_all(&anchor).unwrap();
        fs::write(anchor.join("cgroup.controllers"), controllers).unwrap();
        fs::write(anchor.join("cgroup.subtree_control"), "").unwrap();
        fs::write(anchor.join("cgroup.procs"), procs).unwrap();
        anchor
    }

    #[test]
    fn auto_degrades_once_with_reason_and_required_fails_loudly() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory pids\n", "1\n42\n");

        let auto = ConfinementHandle::init_at_anchor(
            ConfinementMode::Auto,
            ExecLimits::default(),
            &anchor,
            42,
        )
        .unwrap();
        assert_eq!(auto.backend_status().kind, BackendKind::ProcessPriority);
        assert!(
            auto.backend_status()
                .degraded_reason
                .as_deref()
                .unwrap()
                .contains("peer pid(s) [1]")
        );
        let snap = auto.snapshot_telemetry();
        assert!(snap.service.is_none());
        assert!(snap.exec.is_none());

        let err = ConfinementHandle::init_at_anchor(
            ConfinementMode::Required,
            ExecLimits::default(),
            &anchor,
            42,
        )
        .unwrap_err();
        assert!(err.to_string().contains("peer pid(s) [1]"));
    }

    #[test]
    fn noop_handle_is_process_priority_with_default_concurrency() {
        let handle = ConfinementHandle::noop_for_tests();
        assert_eq!(handle.backend_status().kind, BackendKind::ProcessPriority);
        let spec = handle.prepare_launch().unwrap();
        #[cfg(target_os = "linux")]
        assert!(spec.cgroup_procs_fd.is_none());
        #[cfg(unix)]
        assert!(spec.nice.is_none());
        assert_eq!(spec.concurrency_limit.available_permits(), 32);
    }

    #[cfg(unix)]
    #[test]
    fn process_priority_prepare_launch_clamps_nice_above_self() {
        let self_nice = rustix::process::getpriority_process(None).unwrap();
        let handle = ConfinementHandle::from_init_attempt(
            ConfinementMode::Auto,
            ExecLimits {
                exec_nice_delta: -10,
                ..ExecLimits::default()
            },
            Err(anyhow::anyhow!("no delegation")),
        )
        .unwrap();
        let spec = handle.prepare_launch().unwrap();
        assert!(spec.nice.unwrap() >= self_nice);
        assert_eq!(spec.nice, Some(self_nice.clamp(-20, 19)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deleted_exec_cgroup_procs_fails_prepare_launch_loudly() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory io pids\n", "42\n");
        let handle = ConfinementHandle::init_at_anchor(
            ConfinementMode::Auto,
            ExecLimits::default(),
            &anchor,
            42,
        )
        .unwrap();
        assert_eq!(handle.backend_status().kind, BackendKind::CgroupV2);

        // First confirm prepare_launch succeeds when exec/cgroup.procs is present and writable,
        // then remove it and verify prepare_launch fails loudly without falling back unconfined.
        let exec_procs = anchor.join("exec/cgroup.procs");
        fs::write(&exec_procs, "").unwrap();
        let ok_spec = handle.prepare_launch().unwrap();
        assert!(ok_spec.cgroup_procs_fd.is_some());

        fs::remove_file(&exec_procs).unwrap();
        let err = handle.prepare_launch().unwrap_err();
        assert!(
            err.to_string().contains("refusing unconfined fallback"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.backend_status().kind, BackendKind::CgroupV2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unwritable_exec_cgroup_procs_fails_prepare_launch_loudly() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory pids\n", "42\n");
        let handle = ConfinementHandle::init_at_anchor(
            ConfinementMode::Auto,
            ExecLimits::default(),
            &anchor,
            42,
        )
        .unwrap();
        assert_eq!(handle.backend_status().kind, BackendKind::CgroupV2);

        let exec_procs = anchor.join("exec/cgroup.procs");
        fs::write(&exec_procs, "").unwrap();
        let mut perms = fs::metadata(&exec_procs).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&exec_procs, perms).unwrap();

        let err = handle.prepare_launch().unwrap_err();
        assert!(
            err.to_string().contains("refusing unconfined fallback"),
            "unexpected error: {err:#}"
        );
        assert_eq!(handle.backend_status().kind, BackendKind::CgroupV2);
    }

    #[test]
    fn snapshot_telemetry_returns_service_and_exec_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = make_fake_anchor(&tmp, "cpu memory pids\n", "42\n");
        let handle = ConfinementHandle::init_at_anchor(
            ConfinementMode::Required,
            ExecLimits::default(),
            &anchor,
            42,
        )
        .unwrap();
        fs::write(anchor.join("service/cpu.stat"), "usage_usec 111\n").unwrap();
        fs::write(anchor.join("exec/cpu.stat"), "usage_usec 222\n").unwrap();
        fs::write(anchor.join("exec/memory.peak"), "4096\n").unwrap();

        let snap = handle.snapshot_telemetry();
        assert_eq!(snap.status.kind, BackendKind::CgroupV2);
        assert_eq!(snap.service.unwrap().cpu_usage_usec, Some(111));
        let exec = snap.exec.unwrap();
        assert_eq!(exec.cpu_usage_usec, Some(222));
        assert_eq!(exec.memory_peak, Some(4096));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires writable delegated cgroup v2 scope: systemd-run --user --scope -p Delegate=yes -- cargo test -p kaijutsu-confinement -- --ignored"]
    fn linux_delegated_scope_integration() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let limits = ExecLimits {
            service_cpu_weight: 200,
            service_memory_low_bytes: None,
            exec_cpu_weight: 50,
            exec_memory_high_bytes: None,
            exec_memory_max_bytes: None,
            exec_pids_max: Some(4096),
            exec_nice_delta: 5,
            max_concurrent_launches: 2,
        };
        let handle = ConfinementHandle::init(ConfinementMode::Required, limits).unwrap();
        assert_eq!(handle.backend_status().kind, BackendKind::CgroupV2);
        let anchor = std::path::PathBuf::from(handle.backend_status().anchor_path.as_ref().unwrap());
        assert!(anchor.join("service").is_dir());
        assert!(anchor.join("exec").is_dir());

        // Self must sit in service/.
        let self_cg = fs::read_to_string("/proc/self/cgroup").unwrap();
        assert!(
            self_cg.trim_end().ends_with("/service"),
            "expected self in /service, got {self_cg:?}"
        );

        // Concurrency cap semaphore has 2 permits.
        let spec = handle.prepare_launch().unwrap();
        let p1 = spec.concurrency_limit.clone().try_acquire_owned().unwrap();
        let p2 = spec.concurrency_limit.clone().try_acquire_owned().unwrap();
        assert!(spec.concurrency_limit.clone().try_acquire_owned().is_err());
        drop(p1);
        drop(p2);

        // Spawn child with pre_exec pwrite("0\n") into exec/cgroup.procs.
        let fd = spec.cgroup_procs_fd.clone().unwrap();
        let mut cmd = Command::new("/bin/cat");
        cmd.arg("/proc/self/cgroup");
        // SAFETY: pre_exec only calls rustix raw pwrite with fixed bytes b"0\n" (no alloc/locks).
        unsafe {
            cmd.pre_exec(move || {
                match rustix::io::pwrite(&*fd, b"0\n", 0) {
                    Ok(2) => Ok(()),
                    Ok(_) => Err(std::io::Error::from_raw_os_error(5)),
                    Err(errno) => Err(std::io::Error::from_raw_os_error(errno.raw_os_error())),
                }
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "child failed: {out:?}");
        let child_cg = String::from_utf8_lossy(&out.stdout);
        assert!(
            child_cg.trim_end().ends_with("/exec"),
            "expected child in /exec, got {child_cg:?}"
        );

        // Verify real cpu.stat / memory.peak readback (when controllers are enabled).
        let snap = handle.snapshot_telemetry();
        assert!(snap.service.as_ref().unwrap().cpu_usage_usec.is_some()
            || !handle.backend_status().controllers.iter().any(|c| c == "cpu"));
        if handle.backend_status().controllers.iter().any(|c| c == "memory") {
            let exec_stats = snap.exec.as_ref().unwrap();
            assert!(exec_stats.memory_current.is_some());
            if anchor.join("exec/memory.peak").exists() {
                assert!(exec_stats.memory_peak.is_some());
            }
        }

        // OOM containment test when memory controller is delegated.
        if handle.backend_status().controllers.iter().any(|c| c == "memory") {
            let mem_max_path = anchor.join("exec/memory.max");
            fs::write(&mem_max_path, format!("{}\n", 16 * 1024 * 1024)).unwrap();
            let _ = cgroup::write_optional_cgroup_file(&anchor.join("exec/memory.swap.max"), "0\n");
            let before_oom = handle
                .snapshot_telemetry()
                .exec
                .and_then(|s| s.memory_oom_kills)
                .unwrap_or(0);

            let spec = handle.prepare_launch().unwrap();
            let fd = spec.cgroup_procs_fd.clone().unwrap();
            let mut oom_cmd = Command::new("/usr/bin/python3");
            // Reset inherited negative oom_score_adj (e.g. -1000 from a privileged parent
            // runner) to 0 so the cgroup OOM killer can actually reap the child instead of
            // looping on `oom` with `oom_kill=0`.
            oom_cmd.arg("-c").arg(
                "adj = int(open('/proc/self/oom_score_adj').read().strip())\n\
                 if adj < 0:\n    open('/proc/self/oom_score_adj', 'w').write('0\\n')\n\
                 buf = bytearray(64 * 1024 * 1024)\n\
                 for i in range(0, len(buf), 4096): buf[i] = 1\n",
            );
            // SAFETY: pre_exec only calls pwrite with fixed bytes b"0\n".
            unsafe {
                oom_cmd.pre_exec(move || {
                    match rustix::io::pwrite(&*fd, b"0\n", 0) {
                        Ok(2) => Ok(()),
                        Ok(_) => Err(std::io::Error::from_raw_os_error(5)),
                        Err(errno) => Err(std::io::Error::from_raw_os_error(errno.raw_os_error())),
                    }
                });
            }
            let status = oom_cmd.status().unwrap();
            assert!(!status.success(), "64 MiB child should have been OOM-killed under 16 MiB cap");
            let after_oom = handle
                .snapshot_telemetry()
                .exec
                .and_then(|s| s.memory_oom_kills)
                .unwrap_or(0);
            assert!(
                after_oom > before_oom,
                "expected oom_kill > {before_oom}, got {after_oom}"
            );
        }

        // Deleted target must fail prepare_launch loudly without unconfined fallback.
        let gone_leaf = anchor.join("gone-leaf");
        fs::create_dir(&gone_leaf).unwrap();
        let gone_procs = gone_leaf.join("cgroup.procs");
        assert!(gone_procs.exists());
        fs::remove_dir(&gone_leaf).unwrap();
        assert!(cgroup::open_exec_procs_fd(&gone_procs).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let fake_anchor = make_fake_anchor(&tmp, "cpu memory pids\n", "42\n");
        let fake_handle = ConfinementHandle::init_at_anchor(
            ConfinementMode::Required,
            ExecLimits::default(),
            &fake_anchor,
            42,
        )
        .unwrap();
        fs::write(fake_anchor.join("exec/cgroup.procs"), "").unwrap();
        fs::remove_file(fake_anchor.join("exec/cgroup.procs")).unwrap();
        assert!(fake_handle.prepare_launch().is_err());
    }
}
