//! Shared `Send` wire DTOs and bounds for the `kaijutsu-kaishd` SSH subsystem.
//!
//! Cap'n Proto bindings live in `kaishd.capnp` (compiled in `kaijutsu-wire`
//! and `kaijutsu-kaishd`). `kaijutsu-kernel` never depends on `capnp`; it
//! exchanges these plain Rust types over `mpsc`/`oneshot` channels.

use serde::{Deserialize, Serialize};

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

impl RejectReason {
    /// Guarded commit replies never forward the provider's free-form error text.
    pub fn guarded_commit_message(self, inspection: bool) -> &'static str {
        match self {
            Self::Busy => "provider is busy; nothing ran",
            Self::WorkspaceMismatch => "guarded commit workspace or generation changed; nothing ran",
            Self::InvalidCwd => "guarded commit directory is invalid; nothing ran",
            Self::InvalidProgram => "guarded commit inputs are invalid or unsupported; nothing ran",
            Self::StaleAnchor => "commit inputs changed since inspection; nothing ran",
            Self::PolicyDenied if inspection => "provider could not inspect this commit; nothing ran",
            Self::PolicyDenied => "provider refused the guarded commit; inspected inputs may have changed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_major: u32,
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

// ── Guarded commit DTOs ───────────────────────────────────────────────

pub const MAX_COMMIT_ADDED_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_COMMIT_REMOTES_BYTES: usize = 64 * 1024;
pub const MAX_COMMIT_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_COMMIT_EMAIL_BYTES: usize = 1024;
pub const MAX_COMMIT_DIRS: usize = 32;
pub const MAX_COMMIT_DIR_BYTES: usize = 8 * 1024;
pub const MAX_COMMIT_MESSAGES: usize = 64;
pub const MAX_COMMIT_PROGRAM_BYTES: usize = 256 * 1024;
pub const MAX_COMMIT_CWD_BYTES: usize = 4096;
pub const MAX_COMMIT_ENV_VARS: usize = 1024;
pub const MAX_COMMIT_ENV_BYTES: usize = 256 * 1024;
pub const COMMIT_FINGERPRINT_VERSION: u16 = 1;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub run: RunKaishRequest,
    pub dirs: Vec<String>,
    pub messages: Vec<String>,
}

impl std::fmt::Debug for CommitRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommitRequest { .. }")
    }
}

impl CommitRequest {
    pub fn validate(&self) -> Result<(), String> {
        let run = &self.run;
        if run.read_only || run.background || run.stdin.is_some() {
            return Err("guarded commit requires a writable foreground request without stdin".into());
        }
        if !valid_label(&run.op_id) || !valid_label(&run.workspace) || !valid_label(&run.generation) {
            return Err("invalid guarded commit operation, workspace, or generation identifier".into());
        }
        if !commit_text(&run.cwd, MAX_COMMIT_CWD_BYTES)
            || !commit_text(&run.program, MAX_COMMIT_PROGRAM_BYTES) || run.program.is_empty()
        {
            return Err("invalid guarded commit directory or program".into());
        }
        if !commit_fields(self.dirs.iter().map(String::as_str), MAX_COMMIT_DIRS, MAX_COMMIT_DIR_BYTES)
            || !self.dirs.iter().all(|dir| !dir.is_empty())
        {
            return Err("invalid guarded commit directory arguments".into());
        }
        if run.env.len() > MAX_COMMIT_ENV_VARS || !commit_fields(
            run.env.iter().flat_map(|var| [var.name.as_str(), var.value.as_str()]),
            2 * MAX_COMMIT_ENV_VARS,
            MAX_COMMIT_ENV_BYTES,
        ) {
            return Err("invalid guarded commit environment".into());
        }
        validate_message_parts(&self.messages)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitFingerprint {
    pub version: u16,
    pub digest: [u8; 32],
}

impl std::fmt::Debug for CommitFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitFingerprint").field("version", &self.version).finish_non_exhaustive()
    }
}

impl CommitFingerprint {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != COMMIT_FINGERPRINT_VERSION {
            return Err("unsupported guarded commit fingerprint version".into());
        }
        if self.digest == [0; 32] {
            return Err("missing guarded commit fingerprint digest".into());
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitEvidence {
    pub fingerprint: CommitFingerprint,
    pub added: String,
    pub message: String,
    pub remotes: String,
    pub author_email: String,
    pub committer_email: String,
}

impl std::fmt::Debug for CommitEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommitEvidence { .. }")
    }
}

impl CommitEvidence {
    pub fn validate(&self) -> Result<(), String> {
        self.fingerprint.validate()?;
        if !commit_text(&self.added, MAX_COMMIT_ADDED_BYTES)
            || !commit_text(&self.message, MAX_COMMIT_MESSAGE_BYTES)
            || self.message.is_empty()
            || !commit_text(&self.remotes, MAX_COMMIT_REMOTES_BYTES)
            || !commit_text(&self.author_email, MAX_COMMIT_EMAIL_BYTES)
            || self.author_email.is_empty()
            || !commit_text(&self.committer_email, MAX_COMMIT_EMAIL_BYTES)
            || self.committer_email.is_empty()
        {
            return Err("invalid or oversized guarded commit evidence".into());
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InspectCommitReply {
    Inspected(CommitEvidence),
    Rejected(Reject),
}

impl std::fmt::Debug for InspectCommitReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inspected(evidence) => f.debug_tuple("Inspected").field(evidence).finish(),
            Self::Rejected(reject) => f.debug_tuple("Rejected").field(&reject.reason).finish(),
        }
    }
}

fn commit_text(text: &str, max: usize) -> bool {
    text.len() <= max && !text.contains('\0')
}

fn commit_fields<'a>(fields: impl Iterator<Item = &'a str>, max_count: usize, mut remaining: usize) -> bool {
    for (i, field) in fields.enumerate() {
        if i >= max_count || !commit_text(field, remaining) {
            return false;
        }
        remaining -= field.len();
    }
    true
}

fn validate_message_parts(messages: &[String]) -> Result<(), String> {
    if messages.is_empty()
        || !commit_fields(messages.iter().map(String::as_str), MAX_COMMIT_MESSAGES, MAX_COMMIT_MESSAGE_BYTES)
    {
        return Err("invalid or oversized guarded commit message arguments".into());
    }
    Ok(())
}

/// Join repeated `-m` arguments and apply the commit writer's Git whitespace mode.
pub fn commit_message(messages: &[String]) -> Result<String, String> {
    validate_message_parts(messages)?;
    let mut joined = String::new();
    for part in messages {
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(part);
        if !joined.ends_with('\n') {
            joined.push('\n');
        }
    }
    let mut message = String::new();
    let mut blank = false;
    for line in joined.split('\n') {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            blank = !message.is_empty();
            continue;
        }
        if blank {
            message.push('\n');
            blank = false;
        }
        message.push_str(line);
        message.push('\n');
    }
    if message.is_empty() || message.len() > MAX_COMMIT_MESSAGE_BYTES {
        return Err("empty or oversized guarded commit message after cleanup".into());
    }
    Ok(message)
}

// ── Typed host-local file operation DTOs ────────────────────────────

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

// ── Shareable-fixture CAS artifact staging DTOs ────────────────────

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
    fn guarded_commit_message_preserves_git_whitespace_mode() {
        let parts = ["\n\t\nSubject \t\r\n".into(), "\n# Keep\n\n\n  Body\u{000b} \n".into()];
        assert_eq!(commit_message(&parts).unwrap(), "Subject\n\n# Keep\n\n  Body\u{000b}\n");
        assert!(commit_message(&[" \r\n\t".into()]).is_err());
        assert!(commit_message(&["ok\0ignored".into()]).is_err());
        assert!(commit_message(&["a".repeat(64 * 1024)]).is_err());
    }

    #[test]
    fn guarded_commit_evidence_limits_are_inclusive_and_debug_is_redacted() {
        let mut evidence = CommitEvidence {
            fingerprint: CommitFingerprint { version: 1, digest: [1; 32] },
            added: "é".repeat(1024 * 1024),
            message: "neutral fixture\n".into(),
            remotes: "origin\thttps://git.example/repo (fetch)".into(),
            author_email: "worker@example.org".into(),
            committer_email: "worker@example.org".into(),
        };
        assert!(evidence.validate().is_ok());
        let debug = format!("{evidence:?}");
        assert!(!debug.contains("neutral fixture") && !debug.contains("worker@example.org"));
        evidence.added.push('a');
        assert!(evidence.validate().is_err());
        evidence.added.clear();
        evidence.fingerprint.version = 0;
        assert!(evidence.validate().is_err());
        evidence.fingerprint.version = 1;
        evidence.fingerprint.digest = [0; 32];
        assert!(evidence.validate().is_err());
        evidence.fingerprint.digest = [1; 32];
        evidence.remotes = "a".repeat(64 * 1024 + 1);
        assert!(evidence.validate().is_err());
    }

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
