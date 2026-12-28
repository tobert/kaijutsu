//! Shared `Send` wire DTOs and bounds for the `kaijutsu-kaishd` SSH subsystem.
//!
//! Cap'n Proto bindings live in `kaishd.capnp` (compiled in `kaijutsu-wire`
//! and `kaijutsu-kaishd`). `kaijutsu-kernel` never depends on `capnp`; it
//! exchanges these plain Rust types over `mpsc`/`oneshot` channels.

use serde::{Deserialize, Serialize};

/// Protocol version spoken by Wave 2+ `kaishd.capnp`.
pub const PROTOCOL_VERSION: u32 = 2;

/// Default per-command output budget requested when a caller does not narrow it.
pub const DEFAULT_OUTPUT_LIMIT_BYTES: u32 = 256 * 1024;

/// Hard per-outcome payload cap (stdout + stderr + data_json) enforced on the wire.
pub const MAX_OUTCOME_PAYLOAD_BYTES: usize = 512 * 1024;

/// Maximum `opIds` queried in a single `queryStatus` call so batched replies
/// stay comfortably within `READER_TRAVERSAL_LIMIT_WORDS`.
pub const MAX_QUERY_STATUS_BATCH: usize = 8;

/// Maximum bytes returned in a single `readArtifact` chunk.
pub const MAX_ARTIFACT_CHUNK_BYTES: u32 = 256 * 1024;

/// Maximum total artifact bytes staged by `stage_remote_artifact` into CAS.
pub const MAX_ARTIFACT_STAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Cap'n Proto `ReaderOptions::traversal_limit_in_words` for both ends of `kaishd.capnp`.
/// 2 MiB of 8-byte words = 16 MiB, covering up to `MAX_QUERY_STATUS_BATCH` max-size outcomes.
pub const READER_TRAVERSAL_LIMIT_WORDS: u64 = 2 * 1024 * 1024;

/// Cap'n Proto `ReaderOptions::nesting_limit` for `kaishd.capnp`.
pub const READER_NESTING_LIMIT: i32 = 32;

/// Bidirectional keepalive `ping()` cadence.
pub const KEEPALIVE_INTERVAL_SECS: u64 = 5;

/// Dead-peer cutoff: a peer that stops answering `ping()` within this window is detached.
pub const KEEPALIVE_TIMEOUT_SECS: u64 = 15;

/// Valid workspace or generation label: `[A-Za-z0-9_-]{1,128}`.
pub fn valid_label(label: &str) -> bool {
    (1..=128).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Valid optional operator-friendly provider label (e.g. `build/linux`):
/// 1..=128 ASCII chars of `[A-Za-z0-9_/-]`, no leading/trailing `/`, no `//`, no `SHA256:`.
pub fn valid_provider_label(label: &str) -> bool {
    (1..=128).contains(&label.len())
        && !label.starts_with('/')
        && !label.ends_with('/')
        && !label.contains("//")
        && !label.starts_with("SHA256:")
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/'))
}

/// Deterministic 4-hex FNV-1a line hash matching `kaijutsu-kernel::file_tools::hashline::line_hash`.
pub fn fnv1a_line_hash(line: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in line.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    format!("{:04x}", h & 0xffff)
}

/// Validate and normalize a workspace-relative cwd (`""` = workspace root).
/// Rejects absolute paths, NUL bytes, backslashes, `.` and `..` segments.
pub fn normalize_rel_cwd(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw == "." {
        return Ok(String::new());
    }
    if raw.starts_with('/') || raw.contains('\0') || raw.contains('\\') {
        return Err(format!("invalid workspace-relative cwd: {raw:?}"));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("workspace-relative cwd escapes root: {raw:?}"));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Provider execution profile advertised in `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    ReadOnly,
    Exec,
}

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Exec => "exec",
        }
    }
}

/// How an executed kaish program finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Termination {
    Normal,
    TimedOut,
    Canceled,
}

/// Pre-execution refusal reason (maps to `ShellStatus::Rejected`, "nothing ran").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    Busy,
    PolicyDenied,
    WorkspaceMismatch,
    InvalidCwd,
    InvalidProgram,
    StaleAnchor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub provider: String,
    pub workspace: String,
    pub workspace_root: String,
    pub generation: String,
    pub boot_id: [u8; 16],
    pub conn_seq: u64,
    pub profile: Profile,
    pub max_concurrent_ops: u32,
    pub confinement_backend: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunKaishRequest {
    pub op_id: String,
    pub workspace: String,
    pub generation: String,
    pub cwd: String,
    pub program: String,
    pub stdin: Option<Vec<u8>>,
    pub env: Vec<EnvVar>,
    pub timeout_ms: u64,
    pub output_limit_bytes: u32,
    pub read_only: bool,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reject {
    pub reason: RejectReason,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub termination: Termination,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub data_json: Option<String>,
    pub content_type: Option<String>,
    pub cwd: String,
    pub truncated: bool,
    pub duration_us: u64,
    pub source_head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunKaishReply {
    Completed(RunOutcome),
    Rejected(Reject),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpStatusState {
    Running,
    Completed(RunOutcome),
    Rejected(Reject),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpStatus {
    pub op_id: String,
    pub state: OpStatusState,
}

// ── Typed host-local file operation DTOs (Wave 3) ────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReadRequest {
    pub workspace: String,
    pub generation: String,
    pub cwd: String,
    pub path: String,
    pub offset: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReadOutcome {
    pub content: String,
    pub total_lines: u32,
    pub shown_from: u32,
    pub shown_to: u32,
    pub truncated: bool,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileReadReply {
    Ok(FileReadOutcome),
    Rejected(Reject),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileEditMode {
    OldString { old_string: String, replace_all: bool },
    Anchor { anchor: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEditRequest {
    pub workspace: String,
    pub generation: String,
    pub cwd: String,
    pub path: String,
    pub mode: FileEditMode,
    pub new_string: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEditOutcome {
    pub message: String,
    pub path: String,
    pub lines_changed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileEditReply {
    Ok(FileEditOutcome),
    Rejected(Reject),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWriteRequest {
    pub workspace: String,
    pub generation: String,
    pub cwd: String,
    pub path: String,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWriteOutcome {
    pub bytes_written: u64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileWriteReply {
    Ok(FileWriteOutcome),
    Rejected(Reject),
}

// ── Shareable-fixture CAS artifact staging DTOs (Wave 1D) ────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadArtifactRequest {
    pub workspace: String,
    pub generation: String,
    pub cwd: String,
    pub path: String,
    pub offset: u64,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadArtifactOutcome {
    pub data: Vec<u8>,
    pub total_bytes: u64,
    pub eof: bool,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadArtifactReply {
    Ok(ReadArtifactOutcome),
    Rejected(Reject),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rel_cwd_handles_root_nested_and_rejects_escapes() {
        assert_eq!(normalize_rel_cwd("").unwrap(), "");
        assert_eq!(normalize_rel_cwd(".").unwrap(), "");
        assert_eq!(normalize_rel_cwd("src/lib/").unwrap(), "src/lib");
        assert_eq!(normalize_rel_cwd("a/./b").unwrap(), "a/b");
        assert!(normalize_rel_cwd("/etc").is_err());
        assert!(normalize_rel_cwd("../secret").is_err());
        assert!(normalize_rel_cwd("a/../b").is_err());
        assert!(normalize_rel_cwd("a\0b").is_err());
    }

    #[test]
    fn provider_label_and_hashline_match_reference() {
        assert!(valid_provider_label("build/linux"));
        assert!(valid_provider_label("laptop-dev_1"));
        assert!(!valid_provider_label("/leading"));
        assert!(!valid_provider_label("trailing/"));
        assert!(!valid_provider_label("a//b"));
        assert!(!valid_provider_label("SHA256:abc"));
        // Matches kaijutsu-kernel::file_tools::hashline::line_hash reference test!
        assert_eq!(fnv1a_line_hash("alpha"), "202b");
    }
}
