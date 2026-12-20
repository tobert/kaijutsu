//! Reads of stored objects: the per-character switch and the record of every read.
//!
//! Any character may read the content-addressed store; `characters.reads_cas`
//! turns that off for one character. Every read through a caller-facing route
//! leaves one `cas_reads` row, allowed or refused, written before the bytes or
//! metadata go back to the caller.

use super::*;

/// The caller-facing route a read arrived by. The stored text is the
/// [`CasReadRoute::as_str`] spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasReadRoute {
    /// `kj cas get`.
    KjGet,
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
}

impl CasReadRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KjGet => "kj cas get",
            Self::KjInfo => "kj cas info",
            Self::KjLs => "kj cas ls",
            Self::KjBlockCat => "kj block cat",
            Self::Shell => "shell",
            Self::Sftp => "sftp",
        }
    }
}

/// One read to decide and record.
#[derive(Debug, Clone, Copy)]
pub struct CasRead<'a> {
    /// The principal that asked (the SSH key's principal, or the context's requester).
    pub requester: PrincipalId,
    /// The character whose `reads_cas` decides the read.
    pub performer: PrincipalId,
    /// The context the read was made from; `None` for SFTP, which names none.
    pub context: Option<ContextId>,
    /// The object read; `None` for a listing.
    pub hash: Option<&'a str>,
    pub route: CasReadRoute,
}

/// Why a read did not happen. `Display` is the message for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasReadStop {
    /// The performer's reads are off; the refusal was recorded.
    Refused(String),
    /// The record could not be written, so the read was not made.
    Unrecorded(String),
}

impl std::fmt::Display for CasReadStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) | Self::Unrecorded(why) => f.write_str(why),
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
    /// the database lock. A principal with no character sheet is allowed. An
    /// `Err` means nothing was recorded and the read must not happen.
    pub fn admit_cas_read(&self, read: &CasRead<'_>) -> KernelDbResult<bool> {
        let allowed = self.character_reads_cas(read.performer)?.unwrap_or(true);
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
        Ok(allowed)
    }

    /// [`Self::admit_cas_read`] in the words a caller reports.
    pub fn cas_read_allowed(&self, read: &CasRead<'_>) -> Result<(), CasReadStop> {
        match self.admit_cas_read(read) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let name = self.name_for(read.performer);
                Err(CasReadStop::Refused(format!(
                    "character '{name}' does not read stored objects; a person turns reads back on with \
                     `kj character set '{name}' --cas`. The refusal is recorded (`kj cas log`)"
                )))
            }
            Err(e) => Err(CasReadStop::Unrecorded(format!("the read was not recorded, so nothing was read: {e}"))),
        }
    }

    /// Recorded reads, newest first, at most `limit`, narrowed to one
    /// performer and to one object when given.
    pub fn cas_reads(
        &self,
        performer: Option<PrincipalId>,
        hash: Option<&str>,
        limit: usize,
    ) -> KernelDbResult<Vec<CasReadRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, read_at, performer, requester, context_id, hash, route, allowed FROM cas_reads
             WHERE (?1 IS NULL OR performer = ?1) AND (?2 IS NULL OR hash = ?2)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![performer.as_ref().map(|p| blob_param(p.as_bytes())), hash, limit as i64],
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A database made before the switch and the record gains both on open,
    /// with every existing character still reading.
    #[test]
    fn an_existing_database_gains_the_switch_and_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let reader = PrincipalId::new();
        {
            let db = KernelDb::open(&path).unwrap();
            db.insert_character(&CharacterRow {
                principal_id: reader, name: "reader".into(), created_at: 0, retired_at: None, handoff_ctx: None,
                root: false, root_ctx: None, rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
            }).unwrap();
            db.conn.execute_batch(
                "DROP INDEX idx_cas_reads_performer; DROP INDEX idx_cas_reads_hash; DROP TABLE cas_reads;
                 ALTER TABLE characters DROP COLUMN reads_cas;",
            ).unwrap();
        }
        let db = KernelDb::open(&path).unwrap();
        assert_eq!(db.character_reads_cas(reader).unwrap(), Some(true));
        let read = CasRead { requester: reader, performer: reader, context: None, hash: Some("ab"), route: CasReadRoute::Sftp };
        assert!(db.admit_cas_read(&read).unwrap());
        assert_eq!(db.cas_reads(Some(reader), None, 10).unwrap().len(), 1);
    }

    /// The listing narrows by performer and by object, newest first.
    #[test]
    fn reads_filter_by_performer_and_by_object() {
        let db = KernelDb::temporary().unwrap();
        let (a, b) = (PrincipalId::new(), PrincipalId::new());
        for (who, hash) in [(a, Some("h1")), (b, Some("h1")), (a, Some("h2")), (a, None)] {
            let read = CasRead { requester: who, performer: who, context: None, hash, route: CasReadRoute::KjGet };
            assert!(db.admit_cas_read(&read).unwrap(), "a principal with no sheet reads");
        }
        let of_a = db.cas_reads(Some(a), None, 10).unwrap();
        assert_eq!(of_a.iter().map(|r| r.hash.as_deref()).collect::<Vec<_>>(), [None, Some("h2"), Some("h1")]);
        let of_h1 = db.cas_reads(None, Some("h1"), 10).unwrap();
        assert_eq!(of_h1.iter().map(|r| r.performer).collect::<Vec<_>>(), [b, a]);
        assert_eq!(db.cas_reads(Some(b), Some("h2"), 10).unwrap(), []);
        assert_eq!(db.cas_reads(None, None, 2).unwrap().len(), 2, "the limit holds");
    }
}
