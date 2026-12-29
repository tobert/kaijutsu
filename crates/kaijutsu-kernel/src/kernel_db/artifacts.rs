//! Revision-scoped artifact catalog, grants, pins, and uniform byte authorization.
//!
//! An artifact is an immutable numbered revision log (`artifact:<id>@<n>`)
//! backed by CAS digests, private by default. Every raw CAS lookup checks
//! [`KernelDb::authorize_cas_hash`] so a private artifact digest never leaks
//! bytes across scopes by raw hash.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use kaijutsu_cas::ContentHash;

use super::*;

/// Maximum display width (in Unicode scalar count / rough display columns)
/// for an artifact subject (`docs/artifacts.md`).
pub const MAX_ARTIFACT_SUBJECT_COLS: usize = 60;

/// Retention class governing GC lifetime (`docs/runtime-and-metabolism.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionClass {
    EphemeralSpill,
    SessionWork,
    PinnedEvidence,
    Library,
}

impl RetentionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EphemeralSpill => "ephemeral_spill",
            Self::SessionWork => "session_work",
            Self::PinnedEvidence => "pinned_evidence",
            Self::Library => "library",
        }
    }
}

impl FromStr for RetentionClass {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ephemeral_spill" | "ephemeral-spill" => Ok(Self::EphemeralSpill),
            "session_work" | "session-work" => Ok(Self::SessionWork),
            "pinned_evidence" | "pinned-evidence" => Ok(Self::PinnedEvidence),
            "library" => Ok(Self::Library),
            other => Err(format!(
                "unknown retention class '{other}' (expected ephemeral_spill, session_work, pinned_evidence, or library)"
            )),
        }
    }
}

impl fmt::Display for RetentionClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Share mode on an [`ArtifactGrantRow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantMode {
    /// Covers only the exact revision named at grant time (`rev == granted_at_rev`).
    ThisRevision,
    /// Forward-only from grant time (`rev >= granted_at_rev`); never exposes
    /// older revisions retroactively.
    Follow,
}

impl GrantMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ThisRevision => "this_revision",
            Self::Follow => "follow",
        }
    }

    pub fn covers(self, granted_at_rev: i64, requested_rev: i64) -> bool {
        match self {
            Self::ThisRevision => requested_rev == granted_at_rev,
            Self::Follow => requested_rev >= granted_at_rev,
        }
    }
}

impl FromStr for GrantMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "this_revision" | "this-revision" | "this" => Ok(Self::ThisRevision),
            "follow" => Ok(Self::Follow),
            other => Err(format!(
                "unknown share mode '{other}' (expected this_revision or follow)"
            )),
        }
    }
}

impl fmt::Display for GrantMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Grant scope preset (`docs/runtime-and-metabolism.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantScope {
    Context,
    SupervisorTree,
    Track,
    Collection,
    House,
}

impl GrantScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Context => "context",
            Self::SupervisorTree => "supervisor_tree",
            Self::Track => "track",
            Self::Collection => "collection",
            Self::House => "house",
        }
    }
}

impl FromStr for GrantScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "context" => Ok(Self::Context),
            "supervisor_tree" | "supervisor-tree" => Ok(Self::SupervisorTree),
            "track" => Ok(Self::Track),
            "collection" => Ok(Self::Collection),
            "house" => Ok(Self::House),
            other => Err(format!(
                "unknown scope preset '{other}' (expected context, supervisor_tree, track, collection, or house)"
            )),
        }
    }
}

impl fmt::Display for GrantScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Independent retention pin kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactPinKind {
    Keep,
    Ask,
    Evidence,
}

impl ArtifactPinKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Ask => "ask",
            Self::Evidence => "evidence",
        }
    }
}

impl FromStr for ArtifactPinKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "keep" => Ok(Self::Keep),
            "ask" => Ok(Self::Ask),
            "evidence" => Ok(Self::Evidence),
            other => Err(format!(
                "unknown pin kind '{other}' (expected keep, ask, or evidence)"
            )),
        }
    }
}

impl fmt::Display for ArtifactPinKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a revision was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactSourceKind {
    Put,
    Update,
    Restore,
    Import,
    Kaishd,
}

impl ArtifactSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Update => "update",
            Self::Restore => "restore",
            Self::Import => "import",
            Self::Kaishd => "kaishd",
        }
    }
}

impl FromStr for ArtifactSourceKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "put" => Ok(Self::Put),
            "update" => Ok(Self::Update),
            "restore" => Ok(Self::Restore),
            "import" => Ok(Self::Import),
            "kaishd" => Ok(Self::Kaishd),
            other => Err(format!("unknown artifact source kind '{other}'")),
        }
    }
}

/// Operation evaluated by the uniform `(revision_or_hash, reader, operation)` seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactOperation {
    Read,
    Info,
    List,
    Update,
    Share,
    Revoke,
    Keep,
    Release,
}

/// Caller identity presented to artifact and raw-CAS authorization checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactReader {
    pub requester: PrincipalId,
    pub performer: PrincipalId,
    pub context: Option<ContextId>,
    /// True only when the transport verified a live `OwnerUserKey` (or
    /// trusted host admin / rc lifecycle). `KernelDb` additionally checks
    /// `is_live_person` for non-system principals.
    pub owner_user_key: bool,
}

/// Decision for a raw CAS digest check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasHashAuth {
    /// Allowed (either a legacy non-artifact blob with `reads_cas = true`,
    /// or an artifact-backed digest where the reader holds a valid grant /
    /// ownership / verified `OwnerUserKey` audit).
    Allowed,
    /// Denied because `characters.reads_cas` is false for the performer.
    ReadsCasOff,
    /// Denied because the digest backs one or more private/scoped artifact
    /// revisions and the reader has no valid grant on any of them.
    ArtifactDenied,
}

/// Parsed `artifact:<id>` or `artifact:<id>@<n>` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub rev: Option<i64>,
}

impl ArtifactRef {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let body = trimmed.strip_prefix("artifact:").unwrap_or(trimmed);
        if body.is_empty() {
            return Err("empty artifact reference (expected 'artifact:<id>' or 'artifact:<id>@<n>')".into());
        }
        let (id, rev) = match body.split_once('@') {
            Some((id, rev_str)) => {
                if id.is_empty() {
                    return Err(format!("invalid artifact reference '{raw}': missing artifact id"));
                }
                let rev: i64 = rev_str.parse().map_err(|_| {
                    format!("invalid revision '@{rev_str}' in '{raw}': expected positive integer")
                })?;
                if rev < 1 {
                    return Err(format!("invalid revision '@{rev}' in '{raw}': revision starts at 1"));
                }
                (id, Some(rev))
            }
            None => (body, None),
        };
        if id.contains(':') || id.contains('@') || id.chars().any(char::is_whitespace) {
            return Err(format!("invalid artifact id '{id}' in '{raw}'"));
        }
        Ok(Self {
            artifact_id: id.to_string(),
            rev,
        })
    }

    pub fn canonical(&self) -> String {
        match self.rev {
            Some(n) => format!("artifact:{}@{n}", self.artifact_id),
            None => format!("artifact:{}", self.artifact_id),
        }
    }
}

impl fmt::Display for ArtifactRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRow {
    pub artifact_id: String,
    pub subject: String,
    pub filename: Option<String>,
    pub retention_class: RetentionClass,
    pub owner_principal: PrincipalId,
    pub owner_context: Option<ContextId>,
    pub current_rev: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRevisionRow {
    pub artifact_id: String,
    pub rev: i64,
    pub content_hash: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub note: Option<String>,
    pub base_rev: Option<i64>,
    pub restored_from_rev: Option<i64>,
    pub request_key: Option<String>,
    pub created_by: PrincipalId,
    pub created_context: Option<ContextId>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactOriginRow {
    pub artifact_id: String,
    pub rev: i64,
    pub actor_id: PrincipalId,
    pub requester_id: PrincipalId,
    pub context_id: Option<ContextId>,
    pub block_key: Option<String>,
    pub turn_id: Option<String>,
    pub tool_call_key: Option<String>,
    pub source_kind: ArtifactSourceKind,
    pub source_path: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactGrantRow {
    pub grant_id: i64,
    pub artifact_id: String,
    pub mode: GrantMode,
    pub granted_at_rev: i64,
    pub scope_preset: GrantScope,
    pub scope_target: String,
    pub granted_by: PrincipalId,
    pub granted_at: i64,
    pub revoked_at: Option<i64>,
    pub revoked_by: Option<PrincipalId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactPinRow {
    pub pin_id: i64,
    pub artifact_id: String,
    pub rev: Option<i64>,
    pub pin_kind: ArtifactPinKind,
    pub reason: Option<String>,
    pub ask_id: Option<String>,
    pub pinned_by: PrincipalId,
    pub pinned_at: i64,
    pub expires_at: Option<i64>,
    pub released_at: Option<i64>,
    pub released_by: Option<PrincipalId>,
}

#[derive(Debug, Clone)]
pub struct NewArtifactOrigin {
    pub actor_id: PrincipalId,
    pub requester_id: PrincipalId,
    pub context_id: Option<ContextId>,
    pub block_key: Option<String>,
    pub turn_id: Option<String>,
    pub tool_call_key: Option<String>,
    pub source_kind: ArtifactSourceKind,
    pub source_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PutArtifactParams {
    pub artifact_id: Option<String>,
    pub subject: String,
    pub filename: Option<String>,
    pub retention_class: RetentionClass,
    pub content_hash: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub note: Option<String>,
    pub request_key: Option<String>,
    pub origin: NewArtifactOrigin,
}

#[derive(Debug, Clone)]
pub struct UpdateArtifactParams {
    pub artifact_id: String,
    pub base_rev: i64,
    pub content_hash: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub note: Option<String>,
    pub request_key: Option<String>,
    pub origin: NewArtifactOrigin,
}

#[derive(Debug, Clone)]
pub struct RestoreArtifactParams {
    pub artifact_id: String,
    pub source_rev: i64,
    pub note: Option<String>,
    pub request_key: Option<String>,
    pub origin: NewArtifactOrigin,
}

pub fn validate_artifact_subject(subject: &str) -> KernelDbResult<String> {
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        return Err(KernelDbError::Validation(
            "artifact subject must not be empty".into(),
        ));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(KernelDbError::Validation(
            "artifact subject must be a single line".into(),
        ));
    }
    let cols = trimmed.chars().count();
    if cols > MAX_ARTIFACT_SUBJECT_COLS {
        return Err(KernelDbError::Validation(format!(
            "artifact subject is {cols} chars; maximum is {MAX_ARTIFACT_SUBJECT_COLS}"
        )));
    }
    Ok(trimmed.to_string())
}

fn generate_artifact_id() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

fn parse_enum_col<T: FromStr<Err = String>>(idx: usize, s: String) -> SqliteResult<T> {
    T::from_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, e.into())
    })
}

fn row_to_artifact(row: &rusqlite::Row<'_>) -> SqliteResult<ArtifactRow> {
    Ok(ArtifactRow {
        artifact_id: row.get(0)?,
        subject: row.get(1)?,
        filename: row.get(2)?,
        retention_class: parse_enum_col(3, row.get(3)?)?,
        owner_principal: read_principal_id(row, 4)?,
        owner_context: read_opt_context_id(row, 5)?,
        current_rev: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn row_to_revision(row: &rusqlite::Row<'_>) -> SqliteResult<ArtifactRevisionRow> {
    Ok(ArtifactRevisionRow {
        artifact_id: row.get(0)?,
        rev: row.get(1)?,
        content_hash: row.get(2)?,
        mime_type: row.get(3)?,
        size_bytes: row.get(4)?,
        note: row.get(5)?,
        base_rev: row.get(6)?,
        restored_from_rev: row.get(7)?,
        request_key: row.get(8)?,
        created_by: read_principal_id(row, 9)?,
        created_context: read_opt_context_id(row, 10)?,
        created_at: row.get(11)?,
    })
}

fn row_to_origin(row: &rusqlite::Row<'_>) -> SqliteResult<ArtifactOriginRow> {
    Ok(ArtifactOriginRow {
        artifact_id: row.get(0)?,
        rev: row.get(1)?,
        actor_id: read_principal_id(row, 2)?,
        requester_id: read_principal_id(row, 3)?,
        context_id: read_opt_context_id(row, 4)?,
        block_key: row.get(5)?,
        turn_id: row.get(6)?,
        tool_call_key: row.get(7)?,
        source_kind: parse_enum_col(8, row.get(8)?)?,
        source_path: row.get(9)?,
        created_at: row.get(10)?,
    })
}

fn row_to_grant(row: &rusqlite::Row<'_>) -> SqliteResult<ArtifactGrantRow> {
    Ok(ArtifactGrantRow {
        grant_id: row.get(0)?,
        artifact_id: row.get(1)?,
        mode: parse_enum_col(2, row.get(2)?)?,
        granted_at_rev: row.get(3)?,
        scope_preset: parse_enum_col(4, row.get(4)?)?,
        scope_target: row.get(5)?,
        granted_by: read_principal_id(row, 6)?,
        granted_at: row.get(7)?,
        revoked_at: row.get(8)?,
        revoked_by: read_opt_principal_id(row, 9)?,
    })
}

fn row_to_pin(row: &rusqlite::Row<'_>) -> SqliteResult<ArtifactPinRow> {
    Ok(ArtifactPinRow {
        pin_id: row.get(0)?,
        artifact_id: row.get(1)?,
        rev: row.get(2)?,
        pin_kind: parse_enum_col(3, row.get(3)?)?,
        reason: row.get(4)?,
        ask_id: row.get(5)?,
        pinned_by: read_principal_id(row, 6)?,
        pinned_at: row.get(7)?,
        expires_at: row.get(8)?,
        released_at: row.get(9)?,
        released_by: read_opt_principal_id(row, 10)?,
    })
}

impl KernelDb {
    /// True only when the caller presented a positively verified `OwnerUserKey`
    /// (or offline host admin CLI). System bypass requires BOTH `performer` and
    /// `requester` to be `PrincipalId::system()`; otherwise requires
    /// `performer == requester` and a live root person character row.
    /// Fails closed on DB errors.
    pub fn is_verified_owner_audit(&self, reader: &ArtifactReader) -> KernelDbResult<bool> {
        if !reader.owner_user_key {
            return Ok(false);
        }
        if reader.performer == PrincipalId::system() && reader.requester == PrincipalId::system() {
            return Ok(true);
        }
        if reader.performer != reader.requester {
            return Ok(false);
        }
        self.is_live_person(reader.performer)
    }

    /// Resolve the caller's acting context: `Some(ctx)` ONLY when
    /// `reader.context == Some(ctx)` and `reader.performer` actually performs
    /// `ctx` (never granted merely by viewing/joining another context).
    pub(crate) fn acting_context(&self, reader: &ArtifactReader) -> KernelDbResult<Option<ContextId>> {
        let Some(ctx_id) = reader.context else {
            return Ok(None);
        };
        let Some(ctx) = self.get_context(ctx_id)? else {
            return Ok(None);
        };
        if let Some(perf) = ctx.performer {
            return Ok((perf == reader.performer).then_some(ctx_id));
        }
        // Context with no performer (e.g., root console): only the creator
        // acting as themselves counts as acting in it.
        if ctx.created_by == reader.performer && reader.performer == reader.requester {
            return Ok(Some(ctx_id));
        }
        Ok(None)
    }

    /// Return all artifact IDs matching exact `id_or_prefix` or prefix (for
    /// authorization-filtered resolution without leaking unauthorized IDs).
    pub fn matching_artifact_ids(&self, id_or_prefix: &str) -> KernelDbResult<Vec<String>> {
        let exact: Option<String> = self
            .conn
            .query_row(
                "SELECT artifact_id FROM artifacts WHERE artifact_id = ?1",
                params![id_or_prefix],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = exact {
            return Ok(vec![id]);
        }
        let pattern = format!("{id_or_prefix}%");
        let mut stmt = self
            .conn
            .prepare("SELECT artifact_id FROM artifacts WHERE artifact_id LIKE ?1 ORDER BY artifact_id ASC")?;
        let matches: Vec<String> = stmt
            .query_map(params![pattern], |r| r.get(0))?
            .collect::<SqliteResult<_>>()?;
        Ok(matches)
    }

    /// Resolve an exact artifact id or unambiguous prefix.
    pub fn resolve_artifact_id(&self, id_or_prefix: &str) -> KernelDbResult<Option<String>> {
        let exact: Option<String> = self
            .conn
            .query_row(
                "SELECT artifact_id FROM artifacts WHERE artifact_id = ?1",
                params![id_or_prefix],
                |r| r.get(0),
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let pattern = format!("{id_or_prefix}%");
        let mut stmt = self
            .conn
            .prepare("SELECT artifact_id FROM artifacts WHERE artifact_id LIKE ?1 LIMIT 2")?;
        let matches: Vec<String> = stmt
            .query_map(params![pattern], |r| r.get(0))?
            .collect::<SqliteResult<_>>()?;
        match matches.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.clone())),
            _ => Err(KernelDbError::Validation(format!(
                "artifact prefix '{id_or_prefix}' is ambiguous; supply more characters"
            ))),
        }
    }

    pub fn get_artifact(&self, artifact_id: &str) -> KernelDbResult<Option<ArtifactRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT artifact_id, subject, filename, retention_class, owner_principal,
                        owner_context, current_rev, created_at, updated_at
                 FROM artifacts WHERE artifact_id = ?1",
                params![artifact_id],
                row_to_artifact,
            )
            .optional()?)
    }

    pub fn get_artifact_revision(
        &self,
        artifact_id: &str,
        rev: i64,
    ) -> KernelDbResult<Option<ArtifactRevisionRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT artifact_id, rev, content_hash, mime_type, size_bytes, note,
                        base_rev, restored_from_rev, request_key, created_by,
                        created_context, created_at
                 FROM artifact_revisions WHERE artifact_id = ?1 AND rev = ?2",
                params![artifact_id, rev],
                row_to_revision,
            )
            .optional()?)
    }

    pub fn get_artifact_origin(
        &self,
        artifact_id: &str,
        rev: i64,
    ) -> KernelDbResult<Option<ArtifactOriginRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT artifact_id, rev, actor_id, requester_id, context_id, block_key,
                        turn_id, tool_call_key, source_kind, source_path, created_at
                 FROM artifact_origins WHERE artifact_id = ?1 AND rev = ?2",
                params![artifact_id, rev],
                row_to_origin,
            )
            .optional()?)
    }

    pub fn list_artifact_revisions(&self, artifact_id: &str) -> KernelDbResult<Vec<ArtifactRevisionRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id, rev, content_hash, mime_type, size_bytes, note,
                    base_rev, restored_from_rev, request_key, created_by,
                    created_context, created_at
             FROM artifact_revisions WHERE artifact_id = ?1 ORDER BY rev ASC",
        )?;
        let rows = stmt
            .query_map(params![artifact_id], row_to_revision)?
            .collect::<SqliteResult<_>>()?;
        Ok(rows)
    }

    pub fn list_artifact_grants(
        &self,
        artifact_id: &str,
        include_revoked: bool,
    ) -> KernelDbResult<Vec<ArtifactGrantRow>> {
        let sql = if include_revoked {
            "SELECT grant_id, artifact_id, mode, granted_at_rev, scope_preset, scope_target,
                    granted_by, granted_at, revoked_at, revoked_by
             FROM artifact_grants WHERE artifact_id = ?1 ORDER BY grant_id ASC"
        } else {
            "SELECT grant_id, artifact_id, mode, granted_at_rev, scope_preset, scope_target,
                    granted_by, granted_at, revoked_at, revoked_by
             FROM artifact_grants WHERE artifact_id = ?1 AND revoked_at IS NULL ORDER BY grant_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(params![artifact_id], row_to_grant)?
            .collect::<SqliteResult<_>>()?;
        Ok(rows)
    }

    pub fn list_artifact_pins(
        &self,
        artifact_id: &str,
        include_inactive: bool,
    ) -> KernelDbResult<Vec<ArtifactPinRow>> {
        let now = now_millis();
        let sql = if include_inactive {
            "SELECT pin_id, artifact_id, rev, pin_kind, reason, ask_id,
                    pinned_by, pinned_at, expires_at, released_at, released_by
             FROM artifact_pins WHERE artifact_id = ?1 ORDER BY pin_id ASC"
        } else {
            "SELECT pin_id, artifact_id, rev, pin_kind, reason, ask_id,
                    pinned_by, pinned_at, expires_at, released_at, released_by
             FROM artifact_pins
             WHERE artifact_id = ?1
               AND released_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?2)
             ORDER BY pin_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = if include_inactive {
            stmt.query_map(params![artifact_id], row_to_pin)?
                .collect::<SqliteResult<_>>()?
        } else {
            stmt.query_map(params![artifact_id, now], row_to_pin)?
                .collect::<SqliteResult<_>>()?
        };
        Ok(rows)
    }

    /// True if `reader` is the owning context / creator of `artifact`.
    /// `artifact_origins` is strictly immutable provenance and never confers
    /// ownership or mutating authority.
    fn is_artifact_owner(
        &self,
        artifact: &ArtifactRow,
        reader: &ArtifactReader,
    ) -> KernelDbResult<bool> {
        if let Some(oc) = artifact.owner_context {
            if let Some(acting) = self.acting_context(reader)? {
                return Ok(acting == oc);
            }
            // Synthetic test context (no `contexts` row): require BOTH exact
            // context_id match AND matching owner_principal so no outsider can
            // impersonate ownership by naming the context.
            if reader.context == Some(oc) && self.get_context(oc)?.is_none() {
                return Ok(reader.performer == artifact.owner_principal);
            }
            // Context-less routes (e.g., SFTP) match only when performer is the
            // owner principal and the owning context is neither archived nor isolated.
            if reader.context.is_none()
                && reader.performer == artifact.owner_principal
                && self.isolated_context_owner(oc)?.is_none()
            {
                let archived = self
                    .get_context(oc)?
                    .is_some_and(|c| c.archived_at.is_some());
                if !archived {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Ok(reader.performer == artifact.owner_principal)
    }

    /// True when `reader_ctx` equals `root_ctx` or descends from `root_ctx`
    /// along `contexts.senpai_ctx` (cycle-bounded; never crosses an isolated
    /// context boundary in either direction).
    fn context_in_supervisor_tree(
        &self,
        reader_ctx: ContextId,
        root_ctx: ContextId,
    ) -> KernelDbResult<bool> {
        if reader_ctx == root_ctx {
            return Ok(true);
        }
        if self.isolated_context_owner(root_ctx)?.is_some()
            || self.isolated_context_owner(reader_ctx)?.is_some()
        {
            return Ok(false);
        }
        let mut cur = reader_ctx;
        let mut visited = HashSet::new();
        for _ in 0..64 {
            if !visited.insert(cur) {
                return Ok(false);
            }
            if self.isolated_context_owner(cur)?.is_some() {
                return Ok(false);
            }
            let parent: Option<ContextId> = self
                .conn
                .query_row(
                    "SELECT senpai_ctx FROM contexts WHERE context_id = ?1",
                    params![blob_param(cur.as_bytes())],
                    |row| read_opt_context_id(row, 0),
                )
                .optional()?
                .flatten();
            match parent {
                Some(p) if p == root_ctx => return Ok(true),
                Some(p) => cur = p,
                None => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Evaluate whether one active grant covers `reader` on `rev`.
    fn grant_matches_reader(
        &self,
        grant: &ArtifactGrantRow,
        rev: i64,
        reader: &ArtifactReader,
    ) -> KernelDbResult<bool> {
        if grant.revoked_at.is_some() || !grant.mode.covers(grant.granted_at_rev, rev) {
            return Ok(false);
        }
        match grant.scope_preset {
            GrantScope::House => {
                // `reads_cas` is already verified by the caller of this helper.
                Ok(true)
            }
            GrantScope::Context => {
                if let Some(hex) = grant.scope_target.strip_prefix("principal:") {
                    let Ok(target) = PrincipalId::parse(hex) else {
                        return Ok(false);
                    };
                    // Match `performer` only — a worker model never inherits
                    // its requester's personal principal grants.
                    return Ok(reader.performer == target);
                }
                let Ok(target_ctx) = ContextId::parse(&grant.scope_target) else {
                    return Ok(false);
                };
                // Only a caller *acting* as `target_ctx` (performing it) holds
                // that context's grant — merely joining/viewing does not.
                if let Some(acting) = self.acting_context(reader)? {
                    return Ok(acting == target_ctx);
                }
                // Context-less routes (e.g., SFTP) match only if the reader is
                // the performer of a live (non-archived), non-isolated target context.
                if reader.context.is_none() && self.isolated_context_owner(target_ctx)?.is_none() {
                    let performer: Option<PrincipalId> = self
                        .conn
                        .query_row(
                            "SELECT performer FROM contexts
                             WHERE context_id = ?1 AND archived_at IS NULL",
                            params![blob_param(target_ctx.as_bytes())],
                            |row| read_opt_principal_id(row, 0),
                        )
                        .optional()?
                        .flatten();
                    return Ok(performer == Some(reader.performer));
                }
                Ok(false)
            }
            GrantScope::SupervisorTree => {
                let Ok(root_ctx) = ContextId::parse(&grant.scope_target) else {
                    return Ok(false);
                };
                match self.acting_context(reader)? {
                    Some(rc) => self.context_in_supervisor_tree(rc, root_ctx),
                    None => Ok(false),
                }
            }
            GrantScope::Track => {
                if grant.scope_target.is_empty() {
                    return Ok(false);
                }
                if let Some(rc) = self.acting_context(reader)? {
                    if self.isolated_context_owner(rc)?.is_some() {
                        return Ok(false);
                    }
                    let attached: bool = self.conn.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM attachments ta
                            JOIN contexts c ON c.context_id = ta.context_id
                            WHERE ta.track_id = ?1 AND ta.context_id = ?2 AND c.archived_at IS NULL
                            UNION ALL
                            SELECT 1 FROM tracks t
                            JOIN contexts c ON c.context_id = t.score_context_id
                            WHERE t.track_id = ?1 AND t.score_context_id = ?2 AND c.archived_at IS NULL
                        )",
                        params![grant.scope_target, blob_param(rc.as_bytes())],
                        |r| r.get(0),
                    )?;
                    return Ok(attached);
                }
                // Context-less routes: allow only if the reader's performer plays
                // a live (non-archived), non-isolated context attached to the track
                // (or its score context).
                let mut stmt = self.conn.prepare(
                    "SELECT c.context_id
                     FROM attachments ta
                     JOIN contexts c ON c.context_id = ta.context_id
                     WHERE ta.track_id = ?1
                       AND c.performer = ?2
                       AND c.archived_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM isolated_contexts ic WHERE ic.context_id = c.context_id)
                     UNION
                     SELECT c.context_id
                     FROM tracks t
                     JOIN contexts c ON c.context_id = t.score_context_id
                     WHERE t.track_id = ?1
                       AND c.performer = ?2
                       AND c.archived_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM isolated_contexts ic WHERE ic.context_id = c.context_id)",
                )?;
                let cids: Vec<ContextId> = stmt
                    .query_map(
                        params![grant.scope_target, blob_param(reader.performer.as_bytes())],
                        |r| read_context_id(r, 0),
                    )?
                    .collect::<SqliteResult<_>>()?;
                for cid in cids {
                    if self.isolated_context_owner(cid)?.is_none() {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            GrantScope::Collection => {
                if grant.scope_target.is_empty() {
                    return Ok(false);
                }
                // Match `performer` only — a worker model never inherits its
                // requester's personal collection membership.
                let granted: bool = self.conn.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM artifact_collection_grants
                        WHERE collection_name = ?1
                          AND principal_id = ?2
                    )",
                    params![
                        grant.scope_target,
                        blob_param(reader.performer.as_bytes()),
                    ],
                    |r| r.get(0),
                )?;
                Ok(granted)
            }
        }
    }

    /// Single uniform `(revision, reader, operation)` authorization check.
    ///
    /// Fails closed on every DB error (`Err`).
    pub fn authorize_artifact_revision(
        &self,
        artifact_id: &str,
        rev: i64,
        reader: &ArtifactReader,
        op: ArtifactOperation,
    ) -> KernelDbResult<bool> {
        if matches!(
            op,
            ArtifactOperation::Read | ArtifactOperation::Info | ArtifactOperation::List
        ) && !self.character_reads_cas(reader.performer)?.unwrap_or(true)
        {
            return Ok(false);
        }

        let Some(artifact) = self.get_artifact(artifact_id)? else {
            return Ok(false);
        };
        if self.get_artifact_revision(artifact_id, rev)?.is_none() {
            return Ok(false);
        }
        if self.is_verified_owner_audit(reader)? {
            return Ok(true);
        }

        // Prevent isolated-context exfiltration via `share`: only verified
        // `OwnerUserKey` may share an artifact whose owning context is isolated.
        if op == ArtifactOperation::Share
            && let Some(oc) = artifact.owner_context
            && self.isolated_context_owner(oc)?.is_some()
        {
            return Ok(false);
        }

        let is_owner = self.is_artifact_owner(&artifact, reader)?;
        match op {
            ArtifactOperation::Update | ArtifactOperation::Share | ArtifactOperation::Revoke => {
                Ok(is_owner)
            }
            ArtifactOperation::Release => {
                // Any reader may release their own `keep` pins; the handler
                // narrows to `pinned_by == reader.performer` unless owner/audit.
                if is_owner {
                    return Ok(true);
                }
                let grants = self.list_artifact_grants(artifact_id, false)?;
                for grant in &grants {
                    if self.grant_matches_reader(grant, rev, reader)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            ArtifactOperation::Read
            | ArtifactOperation::Info
            | ArtifactOperation::List
            | ArtifactOperation::Keep => {
                if is_owner {
                    return Ok(true);
                }
                let grants = self.list_artifact_grants(artifact_id, false)?;
                for grant in &grants {
                    if self.grant_matches_reader(grant, rev, reader)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// Single uniform raw-CAS-digest authorization check.
    ///
    /// **Hard invariant:** Once a CAS digest backs ANY artifact revision, raw
    /// digest lookup MUST satisfy an artifact revision grant (or ownership /
    /// verified `OwnerUserKey`). If the same digest backs multiple revisions
    /// (dedup), authorization on *any* backing revision permits reading those
    /// bytes. Legacy non-artifact CAS blobs preserve existing `reads_cas`
    /// behavior. Fails closed on DB errors.
    pub fn authorize_cas_hash(
        &self,
        hash: &str,
        reader: &ArtifactReader,
    ) -> KernelDbResult<CasHashAuth> {
        if !self.character_reads_cas(reader.performer)?.unwrap_or(true) {
            return Ok(CasHashAuth::ReadsCasOff);
        }
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id, rev FROM artifact_revisions WHERE content_hash = ?1",
        )?;
        let backing: Vec<(String, i64)> = stmt
            .query_map(params![hash], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<SqliteResult<_>>()?;
        if backing.is_empty() {
            return Ok(CasHashAuth::Allowed);
        }
        if self.is_verified_owner_audit(reader)? {
            return Ok(CasHashAuth::Allowed);
        }
        for (artifact_id, rev) in &backing {
            if self.authorize_artifact_revision(artifact_id, *rev, reader, ArtifactOperation::Read)? {
                return Ok(CasHashAuth::Allowed);
            }
        }
        Ok(CasHashAuth::ArtifactDenied)
    }

    /// Convenience boolean wrapper over [`Self::authorize_cas_hash`] for
    /// listings, metadata queries, and chunk continuations. Fails closed on DB
    /// errors (`Err`).
    pub fn can_read_cas_hash(&self, hash: &str, reader: &ArtifactReader) -> KernelDbResult<bool> {
        Ok(self.authorize_cas_hash(hash, reader)? == CasHashAuth::Allowed)
    }

    /// Resolve `artifact:<id>` (strictly latest revision — never silently
    /// substituting an older revision) or `artifact:<id>@<n>` and authorize
    /// `op` for `reader`.
    ///
    /// Never leaks full `artifact_id`, unauthorized prefix collisions, or
    /// `current_rev` when authorization fails: returns an opaque `NotFound`.
    pub fn resolve_and_authorize_artifact(
        &self,
        raw: &str,
        reader: &ArtifactReader,
        op: ArtifactOperation,
    ) -> KernelDbResult<(ArtifactRow, ArtifactRevisionRow)> {
        let parsed = ArtifactRef::parse(raw).map_err(KernelDbError::Validation)?;
        let candidates = self.matching_artifact_ids(&parsed.artifact_id)?;
        let mut authorized = Vec::new();
        for artifact_id in candidates {
            let Some(artifact) = self.get_artifact(&artifact_id)? else {
                continue;
            };
            let rev = parsed.rev.unwrap_or(artifact.current_rev);
            if rev < 1 {
                continue;
            }
            let Some(revision) = self.get_artifact_revision(&artifact_id, rev)? else {
                continue;
            };
            if self.authorize_artifact_revision(&artifact_id, rev, reader, op)? {
                authorized.push((artifact, revision));
                if authorized.len() > 1 {
                    return Err(KernelDbError::Validation(format!(
                        "artifact prefix '{}' is ambiguous; supply more characters",
                        parsed.artifact_id
                    )));
                }
            }
        }
        authorized.into_iter().next().ok_or_else(|| {
            KernelDbError::NotFound(format!("artifact '{raw}' not found"))
        })
    }

    /// Resolve an artifact id/prefix for history viewing without leaking
    /// unauthorized IDs or prefix ambiguity.
    pub fn resolve_artifact_history_for_reader(
        &self,
        raw: &str,
        reader: &ArtifactReader,
    ) -> KernelDbResult<(String, Vec<ArtifactRevisionRow>)> {
        let parsed = ArtifactRef::parse(raw).map_err(KernelDbError::Validation)?;
        let candidates = self.matching_artifact_ids(&parsed.artifact_id)?;
        let mut authorized = Vec::new();
        for artifact_id in candidates {
            let visible = self.artifact_history_for_reader(&artifact_id, reader)?;
            if !visible.is_empty() {
                authorized.push((artifact_id, visible));
                if authorized.len() > 1 {
                    return Err(KernelDbError::Validation(format!(
                        "artifact prefix '{}' is ambiguous; supply more characters",
                        parsed.artifact_id
                    )));
                }
            }
        }
        authorized.into_iter().next().ok_or_else(|| {
            KernelDbError::NotFound(format!("artifact '{raw}' not found"))
        })
    }

    /// Create a new private artifact at revision `@1` atomically (with
    /// optional idempotent retry via `(created_by, request_key)` for `put`).
    pub fn create_artifact(
        &self,
        params: PutArtifactParams,
    ) -> KernelDbResult<(ArtifactRow, ArtifactRevisionRow)> {
        let subject = validate_artifact_subject(&params.subject)?;
        ContentHash::from_str_checked(&params.content_hash).map_err(|e| {
            KernelDbError::Validation(format!("invalid content hash '{}': {e}", params.content_hash))
        })?;
        if params.size_bytes < 0 {
            return Err(KernelDbError::Validation("size_bytes must be >= 0".into()));
        }
        if params.mime_type.trim().is_empty() {
            return Err(KernelDbError::Validation("mime_type must not be empty".into()));
        }

        self.in_transaction(|db| {
            // Idempotent retry for `put` by `(created_by, request_key)` even when
            // `artifact_id` was generated on the original attempt.
            if let Some(rk) = params.request_key.as_deref() {
                let existing: Option<(String, i64, String)> = if let Some(id) = params.artifact_id.as_deref() {
                    db.conn
                        .query_row(
                            "SELECT r.artifact_id, r.rev, o.source_kind
                             FROM artifact_revisions r
                             JOIN artifact_origins o ON o.artifact_id = r.artifact_id AND o.rev = r.rev
                             WHERE r.artifact_id = ?1 AND r.created_by = ?2 AND r.request_key = ?3",
                            params![id, blob_param(params.origin.actor_id.as_bytes()), rk],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()?
                } else {
                    db.conn
                        .query_row(
                            "SELECT r.artifact_id, r.rev, o.source_kind
                             FROM artifact_revisions r
                             JOIN artifact_origins o ON o.artifact_id = r.artifact_id AND o.rev = r.rev
                             WHERE r.created_by = ?1 AND r.request_key = ?2
                             ORDER BY r.created_at ASC
                             LIMIT 1",
                            params![blob_param(params.origin.actor_id.as_bytes()), rk],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()?
                };
                if let Some((existing_id, existing_rev, existing_kind)) = existing {
                    if existing_kind != params.origin.source_kind.as_str() {
                        return Err(KernelDbError::Validation(format!(
                            "request_key '{rk}' was already used for a '{existing_kind}' operation"
                        )));
                    }
                    let art = db
                        .get_artifact(&existing_id)?
                        .ok_or_else(|| KernelDbError::Corrupt(format!("missing artifact {existing_id}")))?;
                    let rev = db
                        .get_artifact_revision(&existing_id, existing_rev)?
                        .ok_or_else(|| KernelDbError::Corrupt(format!("missing rev {existing_id}@{existing_rev}")))?;
                    return Ok((art, rev));
                }
            }

            let artifact_id = params
                .artifact_id
                .clone()
                .unwrap_or_else(generate_artifact_id);
            let now = now_millis();

            db.conn.execute(
                "INSERT INTO artifacts
                    (artifact_id, subject, filename, retention_class, owner_principal,
                     owner_context, current_rev, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                params![
                    artifact_id,
                    subject,
                    params.filename,
                    params.retention_class.as_str(),
                    blob_param(params.origin.actor_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    now,
                ],
            )?;

            db.conn.execute(
                "INSERT INTO artifact_revisions
                    (artifact_id, rev, content_hash, mime_type, size_bytes, note,
                     base_rev, restored_from_rev, request_key, created_by,
                     created_context, created_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8, ?9)",
                params![
                    artifact_id,
                    params.content_hash,
                    params.mime_type,
                    params.size_bytes,
                    params.note,
                    params.request_key,
                    blob_param(params.origin.actor_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    now,
                ],
            )?;

            db.conn.execute(
                "INSERT INTO artifact_origins
                    (artifact_id, rev, actor_id, requester_id, context_id, block_key,
                     turn_id, tool_call_key, source_kind, source_path, created_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    artifact_id,
                    blob_param(params.origin.actor_id.as_bytes()),
                    blob_param(params.origin.requester_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    params.origin.block_key,
                    params.origin.turn_id,
                    params.origin.tool_call_key,
                    params.origin.source_kind.as_str(),
                    params.origin.source_path,
                    now,
                ],
            )?;

            let art = db
                .get_artifact(&artifact_id)?
                .ok_or_else(|| KernelDbError::Corrupt("newly inserted artifact missing".into()))?;
            let rev = db
                .get_artifact_revision(&artifact_id, 1)?
                .ok_or_else(|| KernelDbError::Corrupt("newly inserted revision missing".into()))?;
            Ok((art, rev))
        })
    }

    /// Append a new revision `@<base_rev + 1>` after verifying `base_rev == current_rev`.
    /// Supports idempotent retry via `request_key`.
    pub fn update_artifact(
        &self,
        params: UpdateArtifactParams,
    ) -> KernelDbResult<(ArtifactRow, ArtifactRevisionRow)> {
        ContentHash::from_str_checked(&params.content_hash).map_err(|e| {
            KernelDbError::Validation(format!("invalid content hash '{}': {e}", params.content_hash))
        })?;
        if params.size_bytes < 0 {
            return Err(KernelDbError::Validation("size_bytes must be >= 0".into()));
        }
        if params.mime_type.trim().is_empty() {
            return Err(KernelDbError::Validation("mime_type must not be empty".into()));
        }

        self.in_transaction(|db| {
            let art = db.get_artifact(&params.artifact_id)?.ok_or_else(|| {
                KernelDbError::NotFound(format!("artifact:{} not found", params.artifact_id))
            })?;

            if let Some(ref rk) = params.request_key
                && let Some((existing_rev, existing_kind)) = db
                    .conn
                    .query_row(
                        "SELECT r.rev, o.source_kind
                         FROM artifact_revisions r
                         JOIN artifact_origins o ON o.artifact_id = r.artifact_id AND o.rev = r.rev
                         WHERE r.artifact_id = ?1 AND r.created_by = ?2 AND r.request_key = ?3",
                        params![
                            params.artifact_id,
                            blob_param(params.origin.actor_id.as_bytes()),
                            rk
                        ],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?
            {
                if existing_kind != ArtifactSourceKind::Update.as_str() {
                    return Err(KernelDbError::Validation(format!(
                        "request_key '{rk}' was already used for a '{existing_kind}' operation"
                    )));
                }
                let rev = db
                    .get_artifact_revision(&params.artifact_id, existing_rev)?
                    .ok_or_else(|| KernelDbError::Corrupt("idempotent revision missing".into()))?;
                return Ok((art, rev));
            }

            if art.current_rev != params.base_rev {
                return Err(KernelDbError::Validation(format!(
                    "conflict updating artifact:{}: expected base revision @{}, but current revision is @{}",
                    params.artifact_id, params.base_rev, art.current_rev
                )));
            }

            let next_rev = art.current_rev + 1;
            let now = now_millis();

            db.conn.execute(
                "INSERT INTO artifact_revisions
                    (artifact_id, rev, content_hash, mime_type, size_bytes, note,
                     base_rev, restored_from_rev, request_key, created_by,
                     created_context, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11)",
                params![
                    params.artifact_id,
                    next_rev,
                    params.content_hash,
                    params.mime_type,
                    params.size_bytes,
                    params.note,
                    params.base_rev,
                    params.request_key,
                    blob_param(params.origin.actor_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    now,
                ],
            )?;

            db.conn.execute(
                "INSERT INTO artifact_origins
                    (artifact_id, rev, actor_id, requester_id, context_id, block_key,
                     turn_id, tool_call_key, source_kind, source_path, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    params.artifact_id,
                    next_rev,
                    blob_param(params.origin.actor_id.as_bytes()),
                    blob_param(params.origin.requester_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    params.origin.block_key,
                    params.origin.turn_id,
                    params.origin.tool_call_key,
                    params.origin.source_kind.as_str(),
                    params.origin.source_path,
                    now,
                ],
            )?;

            db.conn.execute(
                "UPDATE artifacts SET current_rev = ?2, updated_at = ?3 WHERE artifact_id = ?1",
                params![params.artifact_id, next_rev, now],
            )?;

            let updated_art = db
                .get_artifact(&params.artifact_id)?
                .ok_or_else(|| KernelDbError::Corrupt("updated artifact missing".into()))?;
            let rev = db
                .get_artifact_revision(&params.artifact_id, next_rev)?
                .ok_or_else(|| KernelDbError::Corrupt("updated revision missing".into()))?;
            Ok((updated_art, rev))
        })
    }

    /// Restore an older revision `@source_rev` by appending a new revision
    /// `@<current_rev + 1>` reusing the exact original CAS digest and metadata.
    pub fn restore_artifact(
        &self,
        params: RestoreArtifactParams,
    ) -> KernelDbResult<(ArtifactRow, ArtifactRevisionRow)> {
        self.in_transaction(|db| {
            let art = db.get_artifact(&params.artifact_id)?.ok_or_else(|| {
                KernelDbError::NotFound(format!("artifact:{} not found", params.artifact_id))
            })?;

            if let Some(ref rk) = params.request_key
                && let Some((existing_rev, existing_kind, existing_restored)) = db
                    .conn
                    .query_row(
                        "SELECT r.rev, o.source_kind, r.restored_from_rev
                         FROM artifact_revisions r
                         JOIN artifact_origins o ON o.artifact_id = r.artifact_id AND o.rev = r.rev
                         WHERE r.artifact_id = ?1 AND r.created_by = ?2 AND r.request_key = ?3",
                        params![
                            params.artifact_id,
                            blob_param(params.origin.actor_id.as_bytes()),
                            rk
                        ],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?)),
                    )
                    .optional()?
            {
                if existing_kind != ArtifactSourceKind::Restore.as_str()
                    || existing_restored != Some(params.source_rev)
                {
                    return Err(KernelDbError::Validation(format!(
                        "request_key '{rk}' was already used for a different operation"
                    )));
                }
                let rev = db
                    .get_artifact_revision(&params.artifact_id, existing_rev)?
                    .ok_or_else(|| KernelDbError::Corrupt("idempotent restore revision missing".into()))?;
                return Ok((art, rev));
            }

            let src = db
                .get_artifact_revision(&params.artifact_id, params.source_rev)?
                .ok_or_else(|| {
                    KernelDbError::NotFound(format!(
                        "artifact:{}@{} not found",
                        params.artifact_id, params.source_rev
                    ))
                })?;

            let next_rev = art.current_rev + 1;
            let now = now_millis();

            db.conn.execute(
                "INSERT INTO artifact_revisions
                    (artifact_id, rev, content_hash, mime_type, size_bytes, note,
                     base_rev, restored_from_rev, request_key, created_by,
                     created_context, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    params.artifact_id,
                    next_rev,
                    src.content_hash,
                    src.mime_type,
                    src.size_bytes,
                    params.note,
                    art.current_rev,
                    params.source_rev,
                    params.request_key,
                    blob_param(params.origin.actor_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    now,
                ],
            )?;

            db.conn.execute(
                "INSERT INTO artifact_origins
                    (artifact_id, rev, actor_id, requester_id, context_id, block_key,
                     turn_id, tool_call_key, source_kind, source_path, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    params.artifact_id,
                    next_rev,
                    blob_param(params.origin.actor_id.as_bytes()),
                    blob_param(params.origin.requester_id.as_bytes()),
                    params.origin.context_id.as_ref().map(|c| blob_param(c.as_bytes())),
                    params.origin.block_key,
                    params.origin.turn_id,
                    params.origin.tool_call_key,
                    ArtifactSourceKind::Restore.as_str(),
                    params.origin.source_path,
                    now,
                ],
            )?;

            db.conn.execute(
                "UPDATE artifacts SET current_rev = ?2, updated_at = ?3 WHERE artifact_id = ?1",
                params![params.artifact_id, next_rev, now],
            )?;

            let updated_art = db
                .get_artifact(&params.artifact_id)?
                .ok_or_else(|| KernelDbError::Corrupt("restored artifact missing".into()))?;
            let rev = db
                .get_artifact_revision(&params.artifact_id, next_rev)?
                .ok_or_else(|| KernelDbError::Corrupt("restored revision missing".into()))?;
            Ok((updated_art, rev))
        })
    }

    /// List artifacts visible to `reader`. Returns `(ArtifactRow, latest_visible_rev)`.
    /// Never exposes private artifacts from outside `reader`'s authorized scope.
    pub fn list_artifacts_for_reader(
        &self,
        reader: &ArtifactReader,
    ) -> KernelDbResult<Vec<(ArtifactRow, i64)>> {
        if !self.character_reads_cas(reader.performer)?.unwrap_or(true) {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id, subject, filename, retention_class, owner_principal,
                    owner_context, current_rev, created_at, updated_at
             FROM artifacts ORDER BY updated_at DESC, artifact_id DESC",
        )?;
        let all: Vec<ArtifactRow> = stmt
            .query_map([], row_to_artifact)?
            .collect::<SqliteResult<_>>()?;
        let mut visible = Vec::new();
        for art in all {
            if art.current_rev < 1 {
                continue;
            }
            if self.authorize_artifact_revision(
                &art.artifact_id,
                art.current_rev,
                reader,
                ArtifactOperation::List,
            )? {
                let rev = art.current_rev;
                visible.push((art, rev));
                continue;
            }
            // Also include artifacts where the reader holds a `this_revision`
            // grant on a specific earlier revision, reporting that highest
            // authorized revision explicitly (never misrepresenting it as latest).
            // Propagate DB errors rather than swallowing them.
            let revs = self.list_artifact_revisions(&art.artifact_id)?;
            let mut highest_authorized = None;
            for r in revs.into_iter().rev() {
                if self.authorize_artifact_revision(
                    &art.artifact_id,
                    r.rev,
                    reader,
                    ArtifactOperation::List,
                )? {
                    highest_authorized = Some(r.rev);
                    break;
                }
            }
            if let Some(highest) = highest_authorized {
                visible.push((art, highest));
            }
        }
        Ok(visible)
    }

    /// Revision history visible to `reader`. Strictly filters every revision
    /// through [`Self::authorize_artifact_revision`] so a `follow` grant never
    /// reveals revisions older than `granted_at_rev`.
    pub fn artifact_history_for_reader(
        &self,
        artifact_id: &str,
        reader: &ArtifactReader,
    ) -> KernelDbResult<Vec<ArtifactRevisionRow>> {
        let all = self.list_artifact_revisions(artifact_id)?;
        let mut visible = Vec::new();
        for rev in all {
            if self.authorize_artifact_revision(
                artifact_id,
                rev.rev,
                reader,
                ArtifactOperation::Info,
            )? {
                visible.push(rev);
            }
        }
        Ok(visible)
    }

    /// Add an active share grant for `artifact_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn create_artifact_grant(
        &self,
        artifact_id: &str,
        mode: GrantMode,
        granted_at_rev: i64,
        scope_preset: GrantScope,
        scope_target: &str,
        granted_by: PrincipalId,
    ) -> KernelDbResult<ArtifactGrantRow> {
        if self.get_artifact_revision(artifact_id, granted_at_rev)?.is_none() {
            return Err(KernelDbError::NotFound(format!(
                "artifact:{artifact_id}@{granted_at_rev} not found"
            )));
        }
        let now = now_millis();
        self.conn.execute(
            "INSERT INTO artifact_grants
                (artifact_id, mode, granted_at_rev, scope_preset, scope_target, granted_by, granted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                artifact_id,
                mode.as_str(),
                granted_at_rev,
                scope_preset.as_str(),
                scope_target,
                blob_param(granted_by.as_bytes()),
                now,
            ],
        )?;
        let grant_id = self.conn.last_insert_rowid();
        self.conn
            .query_row(
                "SELECT grant_id, artifact_id, mode, granted_at_rev, scope_preset, scope_target,
                        granted_by, granted_at, revoked_at, revoked_by
                 FROM artifact_grants WHERE grant_id = ?1",
                params![grant_id],
                row_to_grant,
            )
            .map_err(KernelDbError::Db)
    }

    /// Revoke active grant(s) on `artifact_id` matching optional filters.
    /// Returns the number of grants revoked.
    pub fn revoke_artifact_grants(
        &self,
        artifact_id: &str,
        grant_id: Option<i64>,
        scope_preset: Option<GrantScope>,
        scope_target: Option<&str>,
        revoked_by: PrincipalId,
    ) -> KernelDbResult<usize> {
        let now = now_millis();
        let changed = match (grant_id, scope_preset, scope_target) {
            (Some(gid), _, _) => self.conn.execute(
                "UPDATE artifact_grants SET revoked_at = ?1, revoked_by = ?2
                 WHERE artifact_id = ?3 AND grant_id = ?4 AND revoked_at IS NULL",
                params![now, blob_param(revoked_by.as_bytes()), artifact_id, gid],
            )?,
            (None, Some(scope), Some(target)) => self.conn.execute(
                "UPDATE artifact_grants SET revoked_at = ?1, revoked_by = ?2
                 WHERE artifact_id = ?3 AND scope_preset = ?4 AND scope_target = ?5 AND revoked_at IS NULL",
                params![
                    now,
                    blob_param(revoked_by.as_bytes()),
                    artifact_id,
                    scope.as_str(),
                    target,
                ],
            )?,
            (None, Some(scope), None) => self.conn.execute(
                "UPDATE artifact_grants SET revoked_at = ?1, revoked_by = ?2
                 WHERE artifact_id = ?3 AND scope_preset = ?4 AND revoked_at IS NULL",
                params![
                    now,
                    blob_param(revoked_by.as_bytes()),
                    artifact_id,
                    scope.as_str(),
                ],
            )?,
            (None, None, _) => self.conn.execute(
                "UPDATE artifact_grants SET revoked_at = ?1, revoked_by = ?2
                 WHERE artifact_id = ?3 AND revoked_at IS NULL",
                params![now, blob_param(revoked_by.as_bytes()), artifact_id],
            )?,
        };
        Ok(changed)
    }

    /// Grant `principal_id` read membership in a named artifact collection.
    pub fn grant_collection_access(
        &self,
        collection_name: &str,
        principal_id: PrincipalId,
        granted_by: PrincipalId,
    ) -> KernelDbResult<()> {
        if collection_name.trim().is_empty() {
            return Err(KernelDbError::Validation(
                "collection name must not be empty".into(),
            ));
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO artifact_collection_grants
                (collection_name, principal_id, granted_by, granted_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                collection_name,
                blob_param(principal_id.as_bytes()),
                blob_param(granted_by.as_bytes()),
                now_millis(),
            ],
        )?;
        Ok(())
    }

    /// Revoke `principal_id`'s membership in a named artifact collection.
    pub fn revoke_collection_access(
        &self,
        collection_name: &str,
        principal_id: PrincipalId,
    ) -> KernelDbResult<bool> {
        let n = self.conn.execute(
            "DELETE FROM artifact_collection_grants
             WHERE collection_name = ?1 AND principal_id = ?2",
            params![collection_name, blob_param(principal_id.as_bytes())],
        )?;
        Ok(n > 0)
    }

    /// Create an independent retention pin (`keep`, `ask`, or `evidence`).
    #[allow(clippy::too_many_arguments)]
    pub fn create_artifact_pin(
        &self,
        artifact_id: &str,
        rev: Option<i64>,
        pin_kind: ArtifactPinKind,
        reason: Option<&str>,
        ask_id: Option<&str>,
        pinned_by: PrincipalId,
        expires_at: Option<i64>,
    ) -> KernelDbResult<ArtifactPinRow> {
        if self.get_artifact(artifact_id)?.is_none() {
            return Err(KernelDbError::NotFound(format!(
                "artifact:{artifact_id} not found"
            )));
        }
        if let Some(r) = rev
            && self.get_artifact_revision(artifact_id, r)?.is_none()
        {
            return Err(KernelDbError::NotFound(format!(
                "artifact:{artifact_id}@{r} not found"
            )));
        }
        let now = now_millis();
        self.conn.execute(
            "INSERT INTO artifact_pins
                (artifact_id, rev, pin_kind, reason, ask_id, pinned_by, pinned_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                artifact_id,
                rev,
                pin_kind.as_str(),
                reason,
                ask_id,
                blob_param(pinned_by.as_bytes()),
                now,
                expires_at,
            ],
        )?;
        let pin_id = self.conn.last_insert_rowid();
        self.conn
            .query_row(
                "SELECT pin_id, artifact_id, rev, pin_kind, reason, ask_id,
                        pinned_by, pinned_at, expires_at, released_at, released_by
                 FROM artifact_pins WHERE pin_id = ?1",
                params![pin_id],
                row_to_pin,
            )
            .map_err(KernelDbError::Db)
    }

    /// Release active `keep` pin(s) on `artifact_id`. Never releases `ask` or
    /// `evidence` pins (those clear through their owning ledger/audit flow).
    /// When `only_pinned_by` is `Some(p)`, releases only pins created by `p`.
    pub fn release_keep_pins(
        &self,
        artifact_id: &str,
        rev: Option<i64>,
        pin_id: Option<i64>,
        only_pinned_by: Option<PrincipalId>,
        released_by: PrincipalId,
    ) -> KernelDbResult<usize> {
        let now = now_millis();
        let mut sql = String::from(
            "UPDATE artifact_pins SET released_at = ?1, released_by = ?2
             WHERE artifact_id = ?3 AND pin_kind = 'keep' AND released_at IS NULL",
        );
        let mut bound: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(now),
            rusqlite::types::Value::Blob(released_by.as_bytes().to_vec()),
            rusqlite::types::Value::Text(artifact_id.to_string()),
        ];
        if let Some(pid) = pin_id {
            bound.push(rusqlite::types::Value::Integer(pid));
            sql.push_str(&format!(" AND pin_id = ?{}", bound.len()));
        }
        if let Some(r) = rev {
            bound.push(rusqlite::types::Value::Integer(r));
            sql.push_str(&format!(" AND rev = ?{}", bound.len()));
        }
        if let Some(owner) = only_pinned_by {
            bound.push(rusqlite::types::Value::Blob(owner.as_bytes().to_vec()));
            sql.push_str(&format!(" AND pinned_by = ?{}", bound.len()));
        }
        let n = self.conn.execute(&sql, rusqlite::params_from_iter(bound))?;
        Ok(n)
    }

    /// If `hash` is protected from manual `kj cas rm` by an active artifact
    /// pin or a `pinned_evidence` / `library` artifact revision, return a
    /// human-readable reason naming the pin/artifact.
    pub fn cas_hash_retention_blocker(
        &self,
        hash: &str,
        now_ms: i64,
    ) -> KernelDbResult<Option<String>> {
        let pin: Option<(String, Option<i64>, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT p.artifact_id, p.rev, p.pin_kind, p.reason
                 FROM artifact_pins p
                 JOIN artifact_revisions r
                   ON r.artifact_id = p.artifact_id
                  AND (p.rev IS NULL OR p.rev = r.rev)
                 WHERE r.content_hash = ?1
                   AND p.released_at IS NULL
                   AND (p.expires_at IS NULL OR p.expires_at > ?2)
                 LIMIT 1",
                params![hash, now_ms],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((art_id, rev, kind, reason)) = pin {
            let target = match rev {
                Some(n) => format!("artifact:{art_id}@{n}"),
                None => format!("artifact:{art_id}"),
            };
            let detail = reason.map(|r| format!(" ({r})")).unwrap_or_default();
            return Ok(Some(format!(
                "pinned by {target} [{kind}]{detail}"
            )));
        }

        let durable: Option<(String, i64, String)> = self
            .conn
            .query_row(
                "SELECT a.artifact_id, r.rev, a.retention_class
                 FROM artifact_revisions r
                 JOIN artifacts a ON a.artifact_id = r.artifact_id
                 WHERE r.content_hash = ?1
                   AND a.retention_class IN ('pinned_evidence', 'library')
                 LIMIT 1",
                params![hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((art_id, rev, class)) = durable {
            return Ok(Some(format!(
                "retained by artifact:{art_id}@{rev} (retention_class={class})"
            )));
        }
        Ok(None)
    }

    /// Walk every durable CAS root stored in `KernelDb`:
    /// - live (non-deleted) block media chunks and `/v/cas/<ab>/<hash>` refs in
    ///   `block_chunks` and `block_payloads`
    /// - `council_evidence` rows (`system_hash`, `prompt_hash`, `reply_hash`)
    /// - active `artifact_pins` (`keep`, `ask`, `evidence`)
    /// - uncollected `artifact_revisions` (durable classes, active grants,
    ///   live owning context, or within `grace_ms`)
    pub fn collect_db_live_cas_hashes(
        &self,
        grace_ms: i64,
        now_ms: i64,
    ) -> KernelDbResult<HashSet<String>> {
        let mut live = HashSet::new();

        // 1. Live block media, `/v/cas` references, and `manifest <hash>`
        //    pointers across concatenated non-deleted block chunks + payloads.
        {
            let mut stmt = self.conn.prepare(
                "SELECT bc.document_id, bc.principal_id, bc.seq, bc.body, b.content_type, b.role
                 FROM block_chunks bc
                 JOIN blocks b
                   ON b.document_id = bc.document_id
                  AND b.principal_id = bc.principal_id
                  AND b.seq = bc.seq
                 WHERE b.deleted_at IS NULL
                 ORDER BY bc.document_id, bc.principal_id, bc.seq, bc.chunk_no ASC",
            )?;
            let mut rows = stmt.query([])?;
            let mut cur_key: Option<(Vec<u8>, Vec<u8>, i64)> = None;
            let mut cur_body = String::new();
            let mut cur_is_media = false;
            let flush_block = |body: &str, is_media: bool, live: &mut HashSet<String>| {
                if is_media {
                    let trimmed = body.trim();
                    if ContentHash::from_str_checked(trimmed).is_ok() {
                        live.insert(trimmed.to_string());
                    }
                }
                extract_v_cas_hashes(body, live);
                extract_manifest_hashes(body, live);
            };
            while let Some(row) = rows.next()? {
                let doc_id: Vec<u8> = row.get(0)?;
                let prin_id: Vec<u8> = row.get(1)?;
                let seq: i64 = row.get(2)?;
                let chunk_body: String = row.get(3)?;
                let content_type: String = row.get(4)?;
                let role: String = row.get(5)?;
                let key = (doc_id, prin_id, seq);
                if cur_key.as_ref() != Some(&key) {
                    if cur_key.is_some() {
                        flush_block(&cur_body, cur_is_media, &mut live);
                    }
                    cur_key = Some(key);
                    cur_body.clear();
                    cur_is_media = role == "asset"
                        || content_type == kaijutsu_types::ContentType::Media.as_mime()
                        || content_type.starts_with("image/")
                        || content_type.starts_with("audio/")
                        || content_type.starts_with("video/");
                }
                cur_body.push_str(&chunk_body);
            }
            if cur_key.is_some() {
                flush_block(&cur_body, cur_is_media, &mut live);
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT bp.resource, bp.output, bp.shell_envelope,
                        bp.stderr, bp.model_content, bp.tool_input
                 FROM block_payloads bp
                 JOIN blocks b
                   ON b.document_id = bp.document_id
                  AND b.principal_id = bp.principal_id
                  AND b.seq = bp.seq
                 WHERE b.deleted_at IS NULL
                   AND (bp.resource IS NOT NULL OR bp.output IS NOT NULL
                        OR bp.shell_envelope IS NOT NULL OR bp.stderr IS NOT NULL
                        OR bp.model_content IS NOT NULL OR bp.tool_input IS NOT NULL)",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for idx in 0..6 {
                    if let Some(text) = row.get::<_, Option<String>>(idx)? {
                        extract_v_cas_hashes(&text, &mut live);
                        extract_manifest_hashes(&text, &mut live);
                    }
                }
            }
        }

        // 2. council_evidence (if present).
        if Self::has_table(&self.conn, "council_evidence")? {
            let mut stmt = self.conn.prepare(
                "SELECT system_hash, prompt_hash, reply_hash FROM council_evidence",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for idx in 0..3 {
                    if let Some(h) = row.get::<_, Option<String>>(idx)?
                        && ContentHash::from_str_checked(&h).is_ok()
                    {
                        live.insert(h);
                    }
                }
            }
        }

        // 3. ALL active artifact_pins (keep, ask, evidence).
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT r.content_hash
                 FROM artifact_pins p
                 JOIN artifact_revisions r
                   ON r.artifact_id = p.artifact_id
                  AND (p.rev IS NULL OR p.rev = r.rev)
                 WHERE p.released_at IS NULL
                   AND (p.expires_at IS NULL OR p.expires_at > ?1)",
            )?;
            let mut rows = stmt.query(params![now_ms])?;
            while let Some(row) = rows.next()? {
                live.insert(row.get(0)?);
            }
        }

        // 4. Uncollected artifact_revisions:
        //    - library / pinned_evidence: always live
        //    - active grant covering the revision: live
        //    - session_work / ephemeral_spill: live unless its owning context
        //      has been archived AND the revision is older than the grace window
        let cutoff = now_ms.saturating_sub(grace_ms.max(0));
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT r.content_hash
                 FROM artifact_revisions r
                 JOIN artifacts a ON a.artifact_id = r.artifact_id
                 LEFT JOIN contexts c ON c.context_id = a.owner_context
                 WHERE a.retention_class IN ('library', 'pinned_evidence')
                    OR r.created_at >= ?1
                    OR a.owner_context IS NULL
                    OR c.archived_at IS NULL
                    OR EXISTS (
                        SELECT 1 FROM artifact_grants g
                        WHERE g.artifact_id = r.artifact_id
                          AND g.revoked_at IS NULL
                          AND (
                              (g.mode = 'this_revision' AND r.rev = g.granted_at_rev)
                              OR (g.mode = 'follow' AND r.rev >= g.granted_at_rev)
                          )
                    )",
            )?;
            let mut rows = stmt.query(params![cutoff])?;
            while let Some(row) = rows.next()? {
                live.insert(row.get(0)?);
            }
        }

        Ok(live)
    }
}

/// Extract any `/v/cas/<ab>/<32-hex>` content hashes embedded in text (e.g.,
/// truncated shell spill notices or media resource descriptors). Uses pure
/// ASCII byte checks so multi-byte UTF-8 following `/v/cas/` never panics.
pub(crate) fn extract_v_cas_hashes(text: &str, out: &mut HashSet<String>) {
    const NEEDLE: &[u8] = b"/v/cas/";
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + NEEDLE.len() <= bytes.len() {
        if let Some(rel) = bytes[i..].windows(NEEDLE.len()).position(|w| w == NEEDLE) {
            let start = i + rel + NEEDLE.len();
            // Expect `<ab>/<32-hex>` = 2 + 1 + 32 = 35 ASCII bytes.
            if start + 35 <= bytes.len()
                && bytes[start + 2] == b'/'
                && bytes[start..start + 2].iter().all(|b| b.is_ascii_hexdigit())
                && bytes[start + 3..start + 35].iter().all(|b| b.is_ascii_hexdigit())
            {
                let prefix = std::str::from_utf8(&bytes[start..start + 2]).unwrap_or("");
                let hash = std::str::from_utf8(&bytes[start + 3..start + 35]).unwrap_or("");
                if let Ok(parsed) = ContentHash::from_str_checked(hash)
                    && parsed.prefix() == prefix
                {
                    out.insert(parsed.to_string());
                }
            }
            i = start;
        } else {
            break;
        }
    }
}

/// Extract audio snapshot manifest references (`manifest <32-hex>`) from text
/// using pure ASCII byte checks.
pub(crate) fn extract_manifest_hashes(text: &str, out: &mut HashSet<String>) {
    const NEEDLE: &[u8] = b"manifest ";
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + NEEDLE.len() <= bytes.len() {
        if let Some(rel) = bytes[i..].windows(NEEDLE.len()).position(|w| w == NEEDLE) {
            let start = i + rel + NEEDLE.len();
            if start + 32 <= bytes.len()
                && bytes[start..start + 32].iter().all(|b| b.is_ascii_hexdigit())
                && (start + 32 == bytes.len() || !bytes[start + 32].is_ascii_hexdigit())
            {
                let hash = std::str::from_utf8(&bytes[start..start + 32]).unwrap_or("");
                if let Ok(parsed) = ContentHash::from_str_checked(hash) {
                    out.insert(parsed.to_string());
                }
            }
            i = start;
        } else {
            break;
        }
    }
}
