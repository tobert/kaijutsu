//! Reads of stored objects: the per-character switch and the record of every read.
//!
//! Any character may read the content-addressed store; `characters.reads_cas`
//! turns that off for one character. Every read through a caller-facing route
//! ([`CasReadRoute`]: `kj`, kaish, SFTP and the RPC `Vfs` capability) leaves
//! one `cas_reads` row, allowed or refused, written before the bytes or
//! metadata go back to the caller. A route that reads in pieces records once
//! per object, not once per piece; a media-type filter over many blocks
//! records once per command.

use super::*;

/// The caller-facing route a read arrived by. The stored text is the
/// [`CasReadRoute::as_str`] spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasReadRoute {
    /// `kj cas get`.
    KjGet,
    /// A source object used by `kj audio render`.
    KjAudioRender,
    /// `kj cas info`.
    KjInfo,
    /// `kj cas ls`: a listing, with no object named.
    KjLs,
    /// `kj block cat` of a block whose content is a stored object.
    KjBlockCat,
    /// A shell read of a `/v/cas` object (`cat`, `cp`, `head` in kaish).
    Shell,
    /// An SFTP open of a `/v/cas` object for reading.
    Sftp,
    /// A read of a `/v/cas` object through the RPC `Vfs` capability, which is
    /// how the app fetches stored media.
    RpcVfs,
    /// The media type of a block's stored object, read to filter
    /// `kj block list --content-type` or pick `kj block cat --latest`.
    KjBlockMime,
    /// `kj artifact get`.
    KjArtifactGet,
    /// `kj artifact info`.
    KjArtifactInfo,
    /// `kj artifact list`.
    KjArtifactList,
    /// Remote artifact staging from `kaijutsu-kaishd`.
    KaishdStage,
    /// Model turn media hydration (`resolve_turn_media`).
    TurnMedia,
}

impl CasReadRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KjGet => "kj cas get",
            Self::KjAudioRender => "kj audio render",
            Self::KjInfo => "kj cas info",
            Self::KjLs => "kj cas ls",
            Self::KjBlockCat => "kj block cat",
            Self::Shell => "shell",
            Self::Sftp => "sftp",
            Self::RpcVfs => "rpc vfs",
            Self::KjBlockMime => "kj block mime",
            Self::KjArtifactGet => "kj artifact get",
            Self::KjArtifactInfo => "kj artifact info",
            Self::KjArtifactList => "kj artifact list",
            Self::KaishdStage => "kaishd stage",
            Self::TurnMedia => "turn media",
        }
    }
}

/// Raw `cas_reads` audit retention window before hourly rollup compaction: 7 days.
pub const CAS_READS_RAW_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// One read to decide and record.
#[derive(Debug, Clone, Copy)]
pub struct CasRead<'a> {
    /// The principal that asked (the SSH key's principal, or the context's requester).
    pub requester: PrincipalId,
    /// The character whose `reads_cas` decides the read.
    pub performer: PrincipalId,
    /// The context the read was made from; `None` for SFTP, which names none,
    /// and for an RPC `Vfs` read on a connection that has joined no context.
    pub context: Option<ContextId>,
    /// The object read; `None` for a listing.
    pub hash: Option<&'a str>,
    pub route: CasReadRoute,
    /// True only when the transport verified a live `OwnerUserKey` (or
    /// trusted host admin / rc lifecycle) for this request.
    pub owner_user_key: bool,
}

impl<'a> CasRead<'a> {
    pub fn reader(&self) -> ArtifactReader {
        ArtifactReader {
            requester: self.requester,
            performer: self.performer,
            context: self.context,
            owner_user_key: self.owner_user_key,
        }
    }
}

/// One rolled-up hourly bucket from `cas_reads_hourly`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasReadHourlyRow {
    pub hour_start_ms: i64,
    pub performer: PrincipalId,
    pub route: String,
    pub allowed: bool,
    pub read_count: i64,
}

/// Summary returned by [`KernelDb::compact_cas_reads`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CasReadsCompactionReport {
    pub compacted_raw_rows: usize,
    pub buckets_touched: usize,
    pub cutoff_ms: i64,
}

/// Why a read did not happen. `Display` is the message for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasReadStop {
    /// The performer's `reads_cas` switch is off; the refusal was recorded.
    Refused(String),
    /// The hash backs a private artifact outside the caller's scope; recorded
    /// as `allowed = 0` but surfaced opaquely as not-found to avoid an existence
    /// oracle.
    NotFound(String),
    /// The record could not be written, so the read was not made.
    Unrecorded(String),
}

impl std::fmt::Display for CasReadStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) | Self::NotFound(why) | Self::Unrecorded(why) => f.write_str(why),
        }
    }
}

/// One recorded read, newest first from [`KernelDb::cas_reads`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasReadRow {
    pub id: i64,
    pub read_at: i64,
    pub performer: PrincipalId,
    pub requester: PrincipalId,
    pub context: Option<ContextId>,
    pub hash: Option<String>,
    pub route: String,
    pub allowed: bool,
}

impl KernelDb {
    /// Whether `principal`'s character may read stored objects: `None` when
    /// the principal has no character sheet.
    pub fn character_reads_cas(&self, principal: PrincipalId) -> KernelDbResult<Option<bool>> {
        let flag: Option<i64> = self
            .conn
            .query_row(
                "SELECT reads_cas FROM characters WHERE principal_id = ?1",
                params![blob_param(principal.as_bytes())],
                |row| row.get(0),
            )
            .optional()?;
        Ok(flag.map(|v| v != 0))
    }

    /// Turn a character's reads of stored objects on or off.
    pub fn set_character_reads_cas(&self, principal: PrincipalId, reads: bool) -> KernelDbResult<()> {
        self.set_character_column("reads_cas", principal, Some(i64::from(reads)))
    }

    /// Decide one read and record it, allowed or refused, in one call under
    /// the database lock. A principal with no character sheet is allowed for
    /// legacy non-artifact blobs; any digest backing an artifact revision
    /// enforces the uniform artifact grant check. An `Err` means nothing was
    /// recorded and the read must not happen.
    pub fn admit_cas_read(&self, read: &CasRead<'_>) -> KernelDbResult<bool> {
        let auth = self.decide_cas_read_auth(read)?;
        let allowed = auth == CasHashAuth::Allowed;
        self.record_cas_read(read, allowed)?;
        Ok(allowed)
    }

    fn decide_cas_read_auth(&self, read: &CasRead<'_>) -> KernelDbResult<CasHashAuth> {
        match read.hash {
            Some(hash) => self.authorize_cas_hash(hash, &read.reader()),
            None => {
                if self.character_reads_cas(read.performer)?.unwrap_or(true) {
                    Ok(CasHashAuth::Allowed)
                } else {
                    Ok(CasHashAuth::ReadsCasOff)
                }
            }
        }
    }

    /// Record a `cas_reads` row directly (used when an artifact-addressed read
    /// has already been decided on a specific revision).
    pub fn record_cas_read(&self, read: &CasRead<'_>, allowed: bool) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO cas_reads (performer, requester, context_id, hash, route, allowed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                blob_param(read.performer.as_bytes()),
                blob_param(read.requester.as_bytes()),
                read.context.as_ref().map(|c| blob_param(c.as_bytes())),
                read.hash,
                read.route.as_str(),
                allowed,
            ],
        )?;
        Ok(())
    }

    /// [`Self::admit_cas_read`] in the words a caller reports.
    pub fn cas_read_allowed(&self, read: &CasRead<'_>) -> Result<(), CasReadStop> {
        let auth = match self.decide_cas_read_auth(read) {
            Ok(a) => a,
            Err(e) => {
                return Err(CasReadStop::Unrecorded(format!(
                    "the read was not recorded, so nothing was read: {e}"
                )));
            }
        };
        let allowed = auth == CasHashAuth::Allowed;
        if let Err(e) = self.record_cas_read(read, allowed) {
            return Err(CasReadStop::Unrecorded(format!(
                "the read was not recorded, so nothing was read: {e}"
            )));
        }
        match auth {
            CasHashAuth::Allowed => Ok(()),
            CasHashAuth::ReadsCasOff => {
                let name = self.name_for(read.performer);
                Err(CasReadStop::Refused(format!(
                    "character '{name}' does not read stored objects; a person turns reads back on with \
                     `kj character set '{name}' --cas`. The refusal is recorded (`kj cas log`)"
                )))
            }
            CasHashAuth::ArtifactDenied => {
                let hash_label = read.hash.unwrap_or("<unknown>");
                Err(CasReadStop::NotFound(format!("not found: {hash_label}")))
            }
        }
    }

    /// Roll raw `cas_reads` rows older than `cutoff_ms` into hourly buckets in
    /// `cas_reads_hourly` and delete the compacted raw rows inside a single
    /// transaction, preserving exact total read counts per
    /// `(hour_start_ms, performer, route, allowed)`.
    pub fn compact_cas_reads(&self, cutoff_ms: i64) -> KernelDbResult<CasReadsCompactionReport> {
        self.in_transaction(|db| {
            let buckets_touched = db.conn.execute(
                "INSERT INTO cas_reads_hourly (hour_start_ms, performer, route, allowed, read_count)
                 SELECT
                     CASE
                         WHEN read_at >= 0 THEN (read_at / 3600000) * 3600000
                         ELSE ((read_at - 3599999) / 3600000) * 3600000
                     END AS hour_start_ms,
                     performer,
                     route,
                     allowed,
                     COUNT(*) AS read_count
                 FROM cas_reads
                 WHERE read_at < ?1
                 GROUP BY
                     CASE
                         WHEN read_at >= 0 THEN (read_at / 3600000) * 3600000
                         ELSE ((read_at - 3599999) / 3600000) * 3600000
                     END,
                     performer,
                     route,
                     allowed
                 ON CONFLICT(hour_start_ms, performer, route, allowed)
                 DO UPDATE SET read_count = read_count + excluded.read_count",
                params![cutoff_ms],
            )?;
            let compacted_raw_rows = db.conn.execute(
                "DELETE FROM cas_reads WHERE read_at < ?1",
                params![cutoff_ms],
            )?;
            Ok(CasReadsCompactionReport {
                compacted_raw_rows,
                buckets_touched,
                cutoff_ms,
            })
        })
    }

    /// Read rolled-up hourly buckets from `cas_reads_hourly`, newest hour first.
    pub fn cas_reads_hourly(
        &self,
        performer: Option<PrincipalId>,
        limit: usize,
    ) -> KernelDbResult<Vec<CasReadHourlyRow>> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = if let Some(p) = performer {
            let mut stmt = self.conn.prepare(
                "SELECT hour_start_ms, performer, route, allowed, read_count
                 FROM cas_reads_hourly
                 WHERE performer = ?1
                 ORDER BY hour_start_ms DESC, route ASC, allowed DESC
                 LIMIT ?2",
            )?;
            let out = stmt
                .query_map(params![blob_param(p.as_bytes()), lim], |r| {
                    Ok(CasReadHourlyRow {
                        hour_start_ms: r.get(0)?,
                        performer: read_principal_id(r, 1)?,
                        route: r.get(2)?,
                        allowed: r.get(3)?,
                        read_count: r.get(4)?,
                    })
                })?
                .collect::<SqliteResult<_>>()?;
            out
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT hour_start_ms, performer, route, allowed, read_count
                 FROM cas_reads_hourly
                 ORDER BY hour_start_ms DESC, performer ASC, route ASC, allowed DESC
                 LIMIT ?1",
            )?;
            let out = stmt
                .query_map(params![lim], |r| {
                    Ok(CasReadHourlyRow {
                        hour_start_ms: r.get(0)?,
                        performer: read_principal_id(r, 1)?,
                        route: r.get(2)?,
                        allowed: r.get(3)?,
                        read_count: r.get(4)?,
                    })
                })?
                .collect::<SqliteResult<_>>()?;
            out
        };
        Ok(rows)
    }

    /// Recorded reads, newest first, at most `limit`, narrowed to one
    /// performer and to one object when given.
    pub fn cas_reads(
        &self,
        performer: Option<PrincipalId>,
        hash: Option<&str>,
        limit: usize,
    ) -> KernelDbResult<Vec<CasReadRow>> {
        let (sql, bound) = cas_reads_query(performer, hash, limit);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(bound),
            |r| {
                Ok(CasReadRow {
                    id: r.get(0)?,
                    read_at: r.get(1)?,
                    performer: read_principal_id(r, 2)?,
                    requester: read_principal_id(r, 3)?,
                    context: read_opt_context_id(r, 4)?,
                    hash: r.get(5)?,
                    route: r.get(6)?,
                    allowed: r.get(7)?,
                })
            },
        )?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }
}

/// The `cas_reads` query for the filters given. Only a present filter enters
/// the `WHERE` clause, so SQLite can search `idx_cas_reads_performer` or
/// `idx_cas_reads_hash`; an `(?1 IS NULL OR performer = ?1)` form scans the table.
fn cas_reads_query(performer: Option<PrincipalId>, hash: Option<&str>, limit: usize) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut filters = Vec::new();
    let mut bound = Vec::new();
    if let Some(performer) = performer {
        bound.push(Value::Blob(performer.as_bytes().to_vec()));
        filters.push(format!("performer = ?{}", bound.len()));
    }
    if let Some(hash) = hash {
        bound.push(Value::Text(hash.to_string()));
        filters.push(format!("hash = ?{}", bound.len()));
    }
    let mut sql = String::from("SELECT id, read_at, performer, requester, context_id, hash, route, allowed FROM cas_reads");
    if !filters.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&filters.join(" AND "));
    }
    bound.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    sql.push_str(&format!(" ORDER BY id DESC LIMIT ?{}", bound.len()));
    (sql, bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing narrows by performer and by object, newest first.
    #[test]
    fn reads_filter_by_performer_and_by_object() {
        let db = KernelDb::temporary().unwrap();
        let (a, b) = (PrincipalId::new(), PrincipalId::new());
        for (who, hash) in [(a, Some("h1")), (b, Some("h1")), (a, Some("h2")), (a, None)] {
            let read = CasRead { requester: who, performer: who, context: None, hash, route: CasReadRoute::KjGet, owner_user_key: false };
            assert!(db.admit_cas_read(&read).unwrap(), "a principal with no sheet reads");
        }
        let of_a = db.cas_reads(Some(a), None, 10).unwrap();
        assert_eq!(of_a.iter().map(|r| r.hash.as_deref()).collect::<Vec<_>>(), [None, Some("h2"), Some("h1")]);
        let of_h1 = db.cas_reads(None, Some("h1"), 10).unwrap();
        assert_eq!(of_h1.iter().map(|r| r.performer).collect::<Vec<_>>(), [b, a]);
        assert_eq!(db.cas_reads(Some(b), Some("h2"), 10).unwrap(), []);
        assert_eq!(db.cas_reads(None, None, 2).unwrap().len(), 2, "the limit holds");
    }

    /// "What did this character read" and "who read this object" search
    /// their index rather than scanning every read.
    #[test]
    fn each_filter_searches_its_index() {
        let db = KernelDb::temporary().unwrap();
        let plan = |performer: Option<PrincipalId>, hash: Option<&str>| {
            let (sql, bound) = cas_reads_query(performer, hash, 10);
            let mut stmt = db.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let details: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(bound), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<SqliteResult<_>>()
                .unwrap();
            details.join("; ")
        };
        let by_character = plan(Some(PrincipalId::new()), None);
        assert!(by_character.contains("idx_cas_reads_performer"), "{by_character}");
        let by_object = plan(None, Some("h1"));
        assert!(by_object.contains("idx_cas_reads_hash"), "{by_object}");
        let by_both = plan(Some(PrincipalId::new()), Some("h1"));
        assert!(by_both.contains("USING INDEX idx_cas_reads_"), "{by_both}");
    }
}
