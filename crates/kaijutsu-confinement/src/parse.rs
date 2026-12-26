//! Pure parsers for Linux procfs and cgroup v2 files, plus Unix nice clamping.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::CgroupStats;

/// Controllers managed by Wave 1 flat confinement.
pub(crate) const SUPPORTED_CONTROLLERS: &[&str] = &["cpu", "memory", "io", "pids"];

/// One `cgroup2` entry extracted from `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cgroup2Mount {
    pub(crate) root: String,
    pub(crate) mount_point: PathBuf,
}

/// Unescape octal escape sequences used in `/proc/self/mountinfo` (`\040`, `\011`, `\012`, `\134`).
pub(crate) fn unescape_mountinfo_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && is_octal_digit(bytes[i + 1])
            && is_octal_digit(bytes[i + 2])
            && is_octal_digit(bytes[i + 3])
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_octal_digit(b: u8) -> bool {
    (b'0'..=b'7').contains(&b)
}

/// Parse all `cgroup2` mounts from `/proc/self/mountinfo`.
pub(crate) fn parse_mountinfo_cgroup2(content: &str) -> Vec<Cgroup2Mount> {
    let mut mounts = Vec::new();
    for line in content.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(sep_idx) = fields.iter().position(|f| *f == "-") else {
            continue;
        };
        if fields.len() <= sep_idx + 1 || fields.len() < 5 {
            continue;
        }
        if fields[sep_idx + 1] != "cgroup2" {
            continue;
        }
        let root = unescape_mountinfo_field(fields[3]);
        let mount_point = PathBuf::from(unescape_mountinfo_field(fields[4]));
        mounts.push(Cgroup2Mount { root, mount_point });
    }
    mounts
}

/// Parse the unified cgroup v2 path (`0::<path>`) from `/proc/self/cgroup`.
pub(crate) fn parse_proc_cgroup_v2_path(content: &str) -> Result<String> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            let path = rest.trim_end_matches('\r');
            if path.ends_with(" (deleted)") {
                bail!("current cgroup v2 path is deleted: {path}");
            }
            if !path.starts_with('/') {
                bail!("invalid cgroup v2 path (must start with '/'): {path}");
            }
            for comp in Path::new(path).components() {
                if matches!(comp, Component::ParentDir) {
                    bail!("invalid cgroup v2 path (contains '..'): {path}");
                }
            }
            return Ok(path.to_string());
        }
    }
    bail!("no unified cgroup v2 entry ('0::') found in /proc/self/cgroup")
}

/// Combine `/proc/self/mountinfo` and `/proc/self/cgroup` contents into an anchor directory path.
pub(crate) fn resolve_anchor_path(mountinfo: &str, proc_cgroup: &str) -> Result<PathBuf> {
    let mounts = parse_mountinfo_cgroup2(mountinfo);
    if mounts.is_empty() {
        bail!("no cgroup2 mount found in /proc/self/mountinfo");
    }
    let cg_path = parse_proc_cgroup_v2_path(proc_cgroup)?;

    // Prefer exact root="/" mount, otherwise the deepest mount root prefix matching cg_path.
    let mut best: Option<(usize, PathBuf)> = None;
    for mount in &mounts {
        let Some(rel) = strip_mount_root(&cg_path, &mount.root) else {
            continue;
        };
        let resolved = if rel.is_empty() {
            mount.mount_point.clone()
        } else {
            mount.mount_point.join(rel)
        };
        let score = mount.root.len();
        if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
            best = Some((score, resolved));
        }
    }

    best.map(|(_, path)| path)
        .with_context(|| format!("no cgroup2 mount covers cgroup path {cg_path}"))
}

fn strip_mount_root<'a>(cg_path: &'a str, mount_root: &str) -> Option<&'a str> {
    if mount_root == "/" {
        return Some(cg_path.trim_start_matches('/'));
    }
    let root = mount_root.trim_end_matches('/');
    if cg_path == root {
        return Some("");
    }
    cg_path
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
}

/// Parse `cgroup.controllers` and return the available Wave 1 controllers in deterministic order.
pub(crate) fn parse_available_controllers(content: &str) -> Vec<String> {
    let present: Vec<&str> = content.split_whitespace().collect();
    SUPPORTED_CONTROLLERS
        .iter()
        .filter(|name| present.contains(name))
        .map(|name| (*name).to_string())
        .collect()
}

/// Parse `cgroup.procs` into a list of PIDs.
pub(crate) fn parse_cgroup_procs(content: &str) -> Result<Vec<u32>> {
    let mut pids = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pid = trimmed
            .parse::<u32>()
            .with_context(|| format!("invalid PID entry in cgroup.procs: {trimmed:?}"))?;
        pids.push(pid);
    }
    Ok(pids)
}

/// Parse a single unsigned integer cgroup file (`memory.current`, `memory.peak`, `pids.current`, `pids.peak`).
pub(crate) fn parse_u64_file(content: &str) -> Option<u64> {
    content.trim().parse::<u64>().ok()
}

/// Parse `cpu.stat` into `(usage_usec, throttled_usec, nr_throttled)`.
pub(crate) fn parse_cpu_stat(content: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let mut usage_usec = None;
    let mut throttled_usec = None;
    let mut nr_throttled = None;
    for line in content.lines() {
        let mut it = line.split_whitespace();
        let (Some(key), Some(val)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(parsed) = val.parse::<u64>() else {
            continue;
        };
        match key {
            "usage_usec" => usage_usec = Some(parsed),
            "throttled_usec" => throttled_usec = Some(parsed),
            "nr_throttled" => nr_throttled = Some(parsed),
            _ => {}
        }
    }
    (usage_usec, throttled_usec, nr_throttled)
}

/// Parse `memory.events` and return `oom_kill`.
pub(crate) fn parse_memory_events_oom_kill(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut it = line.split_whitespace();
        if let (Some("oom_kill"), Some(val)) = (it.next(), it.next()) {
            return val.parse::<u64>().ok();
        }
    }
    None
}

/// Sum `rbytes=` and `wbytes=` across all device lines in `io.stat`.
pub(crate) fn parse_io_stat(content: &str) -> (Option<u64>, Option<u64>) {
    let mut rbytes_total: u64 = 0;
    let mut wbytes_total: u64 = 0;
    let mut saw_rbytes = false;
    let mut saw_wbytes = false;
    let mut saw_nonempty_line = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_nonempty_line = true;
        for token in trimmed.split_whitespace() {
            if let Some(val) = token.strip_prefix("rbytes=")
                && let Ok(parsed) = val.parse::<u64>()
            {
                rbytes_total = rbytes_total.saturating_add(parsed);
                saw_rbytes = true;
            } else if let Some(val) = token.strip_prefix("wbytes=")
                && let Ok(parsed) = val.parse::<u64>()
            {
                wbytes_total = wbytes_total.saturating_add(parsed);
                saw_wbytes = true;
            }
        }
    }

    if !saw_nonempty_line {
        return (Some(0), Some(0));
    }
    (
        saw_rbytes.then_some(rbytes_total),
        saw_wbytes.then_some(wbytes_total),
    )
}

/// Parse `some avg10=<f64>` from a PSI pressure file (`cpu.pressure`, `memory.pressure`, `io.pressure`).
pub(crate) fn parse_psi_some_avg10(content: &str) -> Option<f64> {
    for line in content.lines() {
        let mut it = line.split_whitespace();
        if it.next() != Some("some") {
            continue;
        }
        for token in it {
            if let Some(val) = token.strip_prefix("avg10=")
                && let Ok(parsed) = val.parse::<f64>()
                && parsed.is_finite()
            {
                return Some(parsed);
            }
        }
    }
    None
}

/// Raw optional contents of the cgroup v2 telemetry files for one leaf directory.
#[derive(Default)]
pub(crate) struct RawCgroupFiles<'a> {
    pub(crate) cpu_stat: Option<&'a str>,
    pub(crate) memory_current: Option<&'a str>,
    pub(crate) memory_peak: Option<&'a str>,
    pub(crate) memory_events: Option<&'a str>,
    pub(crate) io_stat: Option<&'a str>,
    pub(crate) pids_current: Option<&'a str>,
    pub(crate) pids_peak: Option<&'a str>,
    pub(crate) cpu_pressure: Option<&'a str>,
    pub(crate) memory_pressure: Option<&'a str>,
    pub(crate) io_pressure: Option<&'a str>,
}

/// Populate `CgroupStats` from raw optional file contents.
pub(crate) fn build_cgroup_stats(files: RawCgroupFiles<'_>) -> CgroupStats {
    let (cpu_usage_usec, cpu_throttled_usec, cpu_nr_throttled) = files
        .cpu_stat
        .map(parse_cpu_stat)
        .unwrap_or((None, None, None));
    let (io_rbytes, io_wbytes) = files.io_stat.map(parse_io_stat).unwrap_or((None, None));

    CgroupStats {
        cpu_usage_usec,
        cpu_throttled_usec,
        cpu_nr_throttled,
        memory_current: files.memory_current.and_then(parse_u64_file),
        memory_peak: files.memory_peak.and_then(parse_u64_file),
        memory_oom_kills: files.memory_events.and_then(parse_memory_events_oom_kill),
        io_rbytes,
        io_wbytes,
        pids_current: files.pids_current.and_then(parse_u64_file),
        pids_peak: files.pids_peak.and_then(parse_u64_file),
        psi_cpu_some_avg10: files.cpu_pressure.and_then(parse_psi_some_avg10),
        psi_memory_some_avg10: files.memory_pressure.and_then(parse_psi_some_avg10),
        psi_io_some_avg10: files.io_pressure.and_then(parse_psi_some_avg10),
    }
}

/// Compute target Unix `nice` clamped to `[self_nice, 19]` so unprivileged callers never raise priority.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn compute_clamped_nice(self_nice: i32, delta: i32) -> i32 {
    let min_allowed = self_nice.clamp(-20, 19);
    self_nice.saturating_add(delta).clamp(min_allowed, 19)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo_and_unescapes_spaces() {
        let mountinfo = "\
22 1 0:21 / /sys rw,nosuid,nodev,noexec,relatime - sysfs sysfs rw
29 22 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw,nsdelegate
30 22 0:27 /sub\\040root /mnt/my\\040cgroup rw - cgroup2 cgroup2 rw
";
        let mounts = parse_mountinfo_cgroup2(mountinfo);
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].root, "/");
        assert_eq!(mounts[0].mount_point, PathBuf::from("/sys/fs/cgroup"));
        assert_eq!(mounts[1].root, "/sub root");
        assert_eq!(mounts[1].mount_point, PathBuf::from("/mnt/my cgroup"));
    }

    #[test]
    fn resolves_anchor_from_root_and_bind_mount() {
        let mountinfo = "29 22 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        let proc_cg = "0::/user.slice/user-1000.slice/app.slice/example.scope\n";
        assert_eq!(
            resolve_anchor_path(mountinfo, proc_cg).unwrap(),
            PathBuf::from("/sys/fs/cgroup/user.slice/user-1000.slice/app.slice/example.scope")
        );

        let bind_mountinfo = "30 22 0:26 /user.slice/app.slice /run/cg rw - cgroup2 cgroup2 rw\n";
        let bind_cg = "0::/user.slice/app.slice/example.scope\n";
        assert_eq!(
            resolve_anchor_path(bind_mountinfo, bind_cg).unwrap(),
            PathBuf::from("/run/cg/example.scope")
        );
    }

    #[test]
    fn rejects_invalid_proc_cgroup_paths() {
        assert!(parse_proc_cgroup_v2_path("1:cpu:/legacy\n").is_err());
        assert!(parse_proc_cgroup_v2_path("0::relative/path\n").is_err());
        assert!(parse_proc_cgroup_v2_path("0::/a/../b\n").is_err());
        assert!(parse_proc_cgroup_v2_path("0::/app.scope (deleted)\n").is_err());
    }

    #[test]
    fn parses_controllers_in_canonical_order() {
        let ctrls = parse_available_controllers("cpuset pids memory io cpu rdma\n");
        assert_eq!(ctrls, vec!["cpu", "memory", "io", "pids"]);
        assert!(parse_available_controllers("cpuset rdma\n").is_empty());
    }

    #[test]
    fn parses_stats_and_psi() {
        let stats = build_cgroup_stats(RawCgroupFiles {
            cpu_stat: Some("usage_usec 12345\nuser_usec 10000\nsystem_usec 2345\nnr_throttled 7\nthrottled_usec 999\n"),
            memory_current: Some("4096\n"),
            memory_peak: Some("8192\n"),
            memory_events: Some("low 0\nhigh 3\nmax 2\noom 1\noom_kill 1\n"),
            io_stat: Some("259:0 rbytes=100 wbytes=200 rios=1 wios=2\n8:0 rbytes=50 wbytes=25\n"),
            pids_current: Some("4\n"),
            pids_peak: Some("12\n"),
            cpu_pressure: Some("some avg10=1.25 avg60=0.50 avg300=0.10 total=123\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
            memory_pressure: Some("some avg10=0.75 avg60=0.25 avg300=0.05 total=45\n"),
            io_pressure: Some("some avg10=0.12 avg60=0.01 avg300=0.00 total=9\n"),
        });
        assert_eq!(stats.cpu_usage_usec, Some(12345));
        assert_eq!(stats.cpu_nr_throttled, Some(7));
        assert_eq!(stats.cpu_throttled_usec, Some(999));
        assert_eq!(stats.memory_current, Some(4096));
        assert_eq!(stats.memory_peak, Some(8192));
        assert_eq!(stats.memory_oom_kills, Some(1));
        assert_eq!(stats.io_rbytes, Some(150));
        assert_eq!(stats.io_wbytes, Some(225));
        assert_eq!(stats.pids_current, Some(4));
        assert_eq!(stats.pids_peak, Some(12));
        assert_eq!(stats.psi_cpu_some_avg10, Some(1.25));
        assert_eq!(stats.psi_memory_some_avg10, Some(0.75));
        assert_eq!(stats.psi_io_some_avg10, Some(0.12));
    }

    #[test]
    fn handles_empty_io_stat_and_missing_files() {
        assert_eq!(parse_io_stat(""), (Some(0), Some(0)));
        assert_eq!(parse_io_stat("malformed\n"), (None, None));
        let empty = build_cgroup_stats(RawCgroupFiles::default());
        assert_eq!(empty, CgroupStats::default());
        assert_eq!(parse_psi_some_avg10("some avg10=NaN\n"), None);
        assert_eq!(parse_psi_some_avg10("full avg10=2.0\n"), None);
    }

    #[test]
    fn clamps_nice_never_below_self_nice() {
        assert_eq!(compute_clamped_nice(0, 5), 5);
        assert_eq!(compute_clamped_nice(18, 5), 19);
        assert_eq!(compute_clamped_nice(19, 5), 19);
        assert_eq!(compute_clamped_nice(0, -5), 0);
        assert_eq!(compute_clamped_nice(10, -3), 10);
        assert_eq!(compute_clamped_nice(-5, 3), -2);
        assert_eq!(compute_clamped_nice(-5, -3), -5);
    }
}
