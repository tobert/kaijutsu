//! Wire contract for `/r` client shares (reverse SFTP):
//!
//! - The `/index` manifest TSV describing offered shares.
//! - The `kaijutsu-generation@kaijutsu.dev` `SSH_FXP_EXTENDED` batched request
//!   (used instead of `ATTRS` extended fields because `russh-sftp` 2.3's
//!   `FileAttributes` does not serialize extended attributes).

use serde::{Deserialize, Serialize};

/// SFTP extended-request name for the batched generation coherence stamp.
/// Required in the client share server's `init()` extensions map.
pub const GENERATION_EXTENSION: &str = "kaijutsu-generation@kaijutsu.dev";

/// Negotiated version string for [`GENERATION_EXTENSION`].
pub const GENERATION_EXTENSION_VERSION: &str = "1";

/// Request payload for [`GENERATION_EXTENSION`]: batched paths for one round trip.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenerationRequest {
    pub paths: Vec<String>,
}

/// Reply payload for [`GENERATION_EXTENSION`]: host mtime-nanos positional with [`GenerationRequest::paths`].
/// Any unresolved path fails the batch (`SSH_FX_NO_SUCH_FILE`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenerationReply {
    pub generations: Vec<u64>,
}

/// One row of a client share server's `/index` manifest (`name\trw\tclient-id\tnick`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareManifestRow {
    /// Share name under `/r/<client-id>/<name>`.
    pub name: String,
    /// Whether offered as read-write (metadata only; no write path yet).
    pub rw: bool,
    /// Claimed installation id (namespace only; authority is the SSH principal).
    pub client_id: String,
    /// Display-only label for the offering client.
    pub nick: String,
}

/// Header row of the manifest TSV — greppable, and lets [`parse_manifest`]
/// skip it unambiguously.
const MANIFEST_HEADER: &str = "name\trw\tclient-id\tnick";

/// Encode a set of shares into the manifest TSV a client's `/index` serves.
/// `client_id`/`nick` are the same for every row of one client's manifest —
/// carried per-row (rather than once) because the kernel parses rows
/// independently and a manifest is a flat TSV, not a nested structure.
pub fn encode_manifest(rows: &[ShareManifestRow]) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(MANIFEST_HEADER);
    out.push('\n');
    for row in rows {
        // Tabs/newlines in a share name or nick would corrupt the TSV; a
        // share name comes from a CLI arg (basename or explicit `name=`), so
        // reject rather than silently mangle — callers validate at parse time
        // (`kaijutsu_client::share_server`), this is the defense-in-depth belt.
        debug_assert!(
            !row.name.contains(['\t', '\n'])
                && !row.client_id.contains(['\t', '\n'])
                && !row.nick.contains(['\t', '\n']),
            "manifest row field must not contain a tab or newline: {row:?}"
        );
        out.push_str(&row.name);
        out.push('\t');
        out.push_str(if row.rw { "rw" } else { "ro" });
        out.push('\t');
        out.push_str(&row.client_id);
        out.push('\t');
        out.push_str(&row.nick);
        out.push('\n');
    }
    out.into_bytes()
}

/// Error parsing a manifest — always the reason the whole session is refused
/// (fail loud; a malformed manifest gets no partial trust).
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("manifest is empty (missing header)")]
    Empty,
    #[error("manifest header {0:?} does not match expected {MANIFEST_HEADER:?}")]
    BadHeader(String),
    #[error("manifest row {0} has {1} columns, expected 4: {2:?}")]
    BadColumnCount(usize, usize, String),
    #[error("manifest row {0} has invalid rw value {1:?} (expected \"ro\" or \"rw\")")]
    BadRw(usize, String),
    #[error("manifest offers no shares")]
    NoShares,
    #[error("manifest rows disagree on client-id: {0:?} vs {1:?}")]
    InconsistentClientId(String, String),
    #[error("manifest rows disagree on nick: {0:?} vs {1:?}")]
    InconsistentNick(String, String),
}

/// Parse a client's `/index` manifest bytes into its rows. Every row must
/// agree on `client_id`/`nick` (one manifest describes one client) — a
/// mismatch is refused rather than picking a winner.
pub fn parse_manifest(bytes: &[u8]) -> Result<Vec<ShareManifestRow>, ManifestError> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    let header = lines.next().ok_or(ManifestError::Empty)?;
    if header != MANIFEST_HEADER {
        return Err(ManifestError::BadHeader(header.to_string()));
    }

    let mut rows = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 4 {
            return Err(ManifestError::BadColumnCount(i, cols.len(), line.to_string()));
        }
        let rw = match cols[1] {
            "rw" => true,
            "ro" => false,
            other => return Err(ManifestError::BadRw(i, other.to_string())),
        };
        rows.push(ShareManifestRow {
            name: cols[0].to_string(),
            rw,
            client_id: cols[2].to_string(),
            nick: cols[3].to_string(),
        });
    }

    if rows.is_empty() {
        return Err(ManifestError::NoShares);
    }
    for row in &rows[1..] {
        if row.client_id != rows[0].client_id {
            return Err(ManifestError::InconsistentClientId(
                rows[0].client_id.clone(),
                row.client_id.clone(),
            ));
        }
        if row.nick != rows[0].nick {
            return Err(ManifestError::InconsistentNick(rows[0].nick.clone(), row.nick.clone()));
        }
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, rw: bool) -> ShareManifestRow {
        ShareManifestRow {
            name: name.to_string(),
            rw,
            client_id: "c-123".to_string(),
            nick: "amy-laptop".to_string(),
        }
    }

    #[test]
    fn round_trips_through_encode_and_parse() {
        let rows = vec![row("downloads", false), row("src", true)];
        let bytes = encode_manifest(&rows);
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with(MANIFEST_HEADER));

        let parsed = parse_manifest(&bytes).unwrap();
        assert_eq!(parsed, rows);
    }

    #[test]
    fn empty_manifest_is_empty_error() {
        assert_eq!(parse_manifest(b""), Err(ManifestError::Empty));
    }

    #[test]
    fn header_only_manifest_is_no_shares() {
        let bytes = format!("{MANIFEST_HEADER}\n").into_bytes();
        assert_eq!(parse_manifest(&bytes), Err(ManifestError::NoShares));
    }

    #[test]
    fn bad_header_is_refused() {
        let bytes = b"garbage\theader\n".to_vec();
        assert!(matches!(parse_manifest(&bytes), Err(ManifestError::BadHeader(_))));
    }

    #[test]
    fn wrong_column_count_is_refused() {
        let bytes = format!("{MANIFEST_HEADER}\nonly\tthree\tcols\n").into_bytes();
        assert!(matches!(
            parse_manifest(&bytes),
            Err(ManifestError::BadColumnCount(0, 3, _))
        ));
    }

    #[test]
    fn bad_rw_value_is_refused() {
        let bytes = format!("{MANIFEST_HEADER}\ndownloads\tmaybe\tc-1\tnick\n").into_bytes();
        assert!(matches!(parse_manifest(&bytes), Err(ManifestError::BadRw(0, _))));
    }

    #[test]
    fn inconsistent_client_id_is_refused() {
        let bytes = format!(
            "{MANIFEST_HEADER}\na\tro\tc-1\tnick\nb\tro\tc-2\tnick\n"
        )
        .into_bytes();
        assert!(matches!(
            parse_manifest(&bytes),
            Err(ManifestError::InconsistentClientId(_, _))
        ));
    }

    #[test]
    fn inconsistent_nick_is_refused() {
        let bytes = format!(
            "{MANIFEST_HEADER}\na\tro\tc-1\tnick-a\nb\tro\tc-1\tnick-b\n"
        )
        .into_bytes();
        assert!(matches!(
            parse_manifest(&bytes),
            Err(ManifestError::InconsistentNick(_, _))
        ));
    }

    #[test]
    fn generation_request_reply_are_plain_serde_structs() {
        let req = GenerationRequest {
            paths: vec!["/downloads/a.txt".to_string(), "/src".to_string()],
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: GenerationRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, back);

        let reply = GenerationReply {
            generations: vec![1, 2],
        };
        let json = serde_json::to_string(&reply).unwrap();
        let back: GenerationReply = serde_json::from_str(&json).unwrap();
        assert_eq!(reply, back);
    }
}
