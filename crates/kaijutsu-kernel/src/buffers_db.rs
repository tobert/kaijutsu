//! `buffers.db`: the durable home of unsaved file text.
//!
//! A file buffer that has been edited and not saved keeps its whole current
//! text in one `file_buffers` row. The file lives beside `kernel.db` and has
//! its own connection behind its own mutex, so an edit's write never waits
//! for, or holds, the kernel database's lock. No conversation invariant
//! commits together with an unsaved edit, which is what makes a separate
//! file safe.
//!
//! `dirty_file_buffers` in `kernel.db` still holds the marker that says a
//! path has unsaved work, and the file's kernel document still holds the
//! text the cache serves. Every write here is made beside those two, and a
//! cold-cache recovery compares the row with the document and records any
//! difference in `file_buffer_divergences`. The document is authoritative
//! until a difference has not been seen for long enough to trust the row.

use std::path::Path;

use kaijutsu_cas::ContentHash;
use rusqlite::{Connection, OptionalExtension, params};

/// Schema version this build writes and understands.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
-- One row per path with unsaved text. `text` is the whole current buffer,
-- rewritten on every recorded edit. `base_hash` is the content hash of the
-- disk bytes the buffer was loaded from, NULL when they were not known (a
-- buffer recovered after a restart). `acked_at` is NULL while the row was
-- recovered from a previous run and nobody has acknowledged it; an edit made
-- in this run sets it.
CREATE TABLE IF NOT EXISTS file_buffers (
    path            TEXT    NOT NULL PRIMARY KEY,
    buffer_id       BLOB    NOT NULL,
    base_hash       TEXT,
    base_generation INTEGER,
    text            TEXT    NOT NULL,
    owner           BLOB,
    context_id      BLOB,
    dirtied_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    acked_at        INTEGER
);

-- One row per recovery where the row and the file document disagreed.
-- `kind` is `row_missing` or `text_differs`. Lengths are in bytes. Hashes
-- are content hashes; the text itself is never stored here.
CREATE TABLE IF NOT EXISTS file_buffer_divergences (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    path           TEXT    NOT NULL,
    detected_at    INTEGER NOT NULL,
    kind           TEXT    NOT NULL,
    document_len   INTEGER NOT NULL,
    buffer_len     INTEGER,
    document_hash  TEXT    NOT NULL,
    buffer_hash    TEXT
);
";

pub type BuffersDbResult<T> = Result<T, rusqlite::Error>;

/// Content hash of buffer text, as `base_hash` and the divergence log spell it.
pub fn text_hash(text: &str) -> String {
    ContentHash::from_data(text.as_bytes()).to_string()
}

/// Why a recovery recorded a divergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DivergenceKind {
    /// The marker and document existed but `file_buffers` had no row.
    RowMissing,
    /// The row's text differs from the document's.
    TextDiffers,
}

impl DivergenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RowMissing => "row_missing",
            Self::TextDiffers => "text_differs",
        }
    }
}

/// One `file_buffers` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferRow {
    pub path: String,
    pub buffer_id: Vec<u8>,
    pub base_hash: Option<String>,
    pub base_generation: Option<u64>,
    pub text: String,
    pub owner: Option<Vec<u8>>,
    pub context_id: Option<Vec<u8>>,
    pub dirtied_at: i64,
    pub updated_at: i64,
    pub acked_at: Option<i64>,
}

/// What a caller supplies to record a buffer's current text.
pub struct BufferWrite<'a> {
    pub path: &'a str,
    pub buffer_id: &'a [u8],
    pub context_id: &'a [u8],
    pub text: &'a str,
    /// Hash of the disk bytes the buffer was loaded from. `None` keeps the
    /// stored value, so a recovered buffer does not forget its base.
    pub base_hash: Option<&'a str>,
    pub base_generation: Option<u64>,
    /// An edit made in this run, so the row counts as acknowledged. `false`
    /// leaves `acked_at` as stored (NULL for a fresh recovered row).
    pub acknowledged: bool,
}

/// One row of `file_buffer_divergences`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    pub path: String,
    pub detected_at: i64,
    pub kind: String,
    pub document_len: u64,
    pub buffer_len: Option<u64>,
    pub document_hash: String,
    pub buffer_hash: Option<String>,
}

/// The divergence count and its most recent rows, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DivergenceReport {
    pub count: u64,
    pub recent: Vec<Divergence>,
}

/// A connection to `buffers.db`.
pub struct BuffersDb {
    conn: Connection,
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl BuffersDb {
    /// The file that sits beside `kernel_db_path`.
    pub fn path_beside(kernel_db_path: &Path) -> std::path::PathBuf {
        kernel_db_path.with_file_name("buffers.db")
    }

    /// Open or create `buffers.db` at `path`, with the same pragmas as
    /// `kernel.db`.
    pub fn open(path: &Path) -> BuffersDbResult<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// A private in-memory database, for a cache that has no `kernel.db`
    /// file to sit beside. It is never shared between handles.
    pub fn open_in_memory() -> BuffersDbResult<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> BuffersDbResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 67108864;",
        )?;
        let found: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA),
                Some(format!(
                    "buffers.db is schema version {found}, newer than the {SCHEMA_VERSION} this build understands"
                )),
            ));
        }
        conn.execute_batch(SCHEMA)?;
        if found < SCHEMA_VERSION {
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }
        Ok(Self { conn })
    }

    /// Record `w.text` as the current unsaved text of `w.path`. A new row
    /// starts a dirty spell; a later write leaves `dirtied_at` alone.
    pub fn upsert(&self, w: &BufferWrite<'_>) -> BuffersDbResult<()> {
        let now = now_millis();
        let acked = w.acknowledged.then_some(now);
        self.conn.execute(
            "INSERT INTO file_buffers
                (path, buffer_id, base_hash, base_generation, text, context_id,
                 dirtied_at, updated_at, acked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET
                buffer_id = excluded.buffer_id,
                base_hash = COALESCE(excluded.base_hash, file_buffers.base_hash),
                base_generation = excluded.base_generation,
                text = excluded.text,
                context_id = excluded.context_id,
                updated_at = excluded.updated_at,
                acked_at = CASE WHEN ?8 IS NOT NULL THEN ?8 ELSE file_buffers.acked_at END",
            params![
                w.path,
                w.buffer_id,
                w.base_hash,
                w.base_generation.map(|g| g as i64),
                w.text,
                w.context_id,
                now,
                acked,
            ],
        )?;
        Ok(())
    }

    /// Rewrite `path`'s row from the document after a recovery: the row is
    /// unacknowledged again, whatever it held before.
    pub fn rewrite_recovered(&self, w: &BufferWrite<'_>) -> BuffersDbResult<()> {
        self.upsert(w)?;
        self.conn.execute(
            "UPDATE file_buffers SET acked_at = NULL WHERE path = ?1",
            params![w.path],
        )?;
        Ok(())
    }

    /// Whether `path` has a row.
    pub fn has(&self, path: &str) -> BuffersDbResult<bool> {
        self.conn
            .query_row("SELECT EXISTS(SELECT 1 FROM file_buffers WHERE path = ?1)", params![path], |r| r.get(0))
    }

    /// Mark `path`'s row as recovered and not yet acknowledged.
    pub fn unacknowledge(&self, path: &str) -> BuffersDbResult<()> {
        self.conn
            .execute("UPDATE file_buffers SET acked_at = NULL WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Stamp `path`'s row as acknowledged. Returns whether a row existed.
    pub fn acknowledge(&self, path: &str) -> BuffersDbResult<bool> {
        let n = self.conn.execute(
            "UPDATE file_buffers SET acked_at = ?2 WHERE path = ?1",
            params![path, now_millis()],
        )?;
        Ok(n > 0)
    }

    /// Delete `path`'s row. Returns whether one existed.
    pub fn delete(&self, path: &str) -> BuffersDbResult<bool> {
        let n = self
            .conn
            .execute("DELETE FROM file_buffers WHERE path = ?1", params![path])?;
        Ok(n > 0)
    }

    /// `path`'s row, if it has one.
    pub fn get(&self, path: &str) -> BuffersDbResult<Option<BufferRow>> {
        self.conn
            .query_row(
                "SELECT path, buffer_id, base_hash, base_generation, text, owner,
                        context_id, dirtied_at, updated_at, acked_at
                 FROM file_buffers WHERE path = ?1",
                params![path],
                |r| {
                    let generation: Option<i64> = r.get(3)?;
                    Ok(BufferRow {
                        path: r.get(0)?,
                        buffer_id: r.get(1)?,
                        base_hash: r.get(2)?,
                        base_generation: generation.map(|g| g as u64),
                        text: r.get(4)?,
                        owner: r.get(5)?,
                        context_id: r.get(6)?,
                        dirtied_at: r.get(7)?,
                        updated_at: r.get(8)?,
                        acked_at: r.get(9)?,
                    })
                },
            )
            .optional()
    }

    /// Every path that has a row, sorted.
    pub fn list_paths(&self) -> BuffersDbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM file_buffers ORDER BY path")?;
        stmt.query_map([], |r| r.get(0))?.collect()
    }

    /// Record that a recovery found `kind` between the row and the document.
    pub fn record_divergence(
        &self,
        path: &str,
        kind: DivergenceKind,
        document_text: &str,
        buffer_text: Option<&str>,
    ) -> BuffersDbResult<()> {
        self.conn.execute(
            "INSERT INTO file_buffer_divergences
                (path, detected_at, kind, document_len, buffer_len, document_hash, buffer_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                path,
                now_millis(),
                kind.as_str(),
                document_text.len() as i64,
                buffer_text.map(|t| t.len() as i64),
                text_hash(document_text),
                buffer_text.map(text_hash),
            ],
        )?;
        Ok(())
    }

    /// How many divergences were recorded, and the newest `limit` of them.
    pub fn divergences(&self, limit: usize) -> BuffersDbResult<DivergenceReport> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM file_buffer_divergences", [], |r| r.get(0))?;
        let mut stmt = self.conn.prepare(
            "SELECT path, detected_at, kind, document_len, buffer_len, document_hash, buffer_hash
             FROM file_buffer_divergences ORDER BY id DESC LIMIT ?1",
        )?;
        let recent = stmt
            .query_map(params![limit as i64], |r| {
                let document_len: i64 = r.get(3)?;
                let buffer_len: Option<i64> = r.get(4)?;
                Ok(Divergence {
                    path: r.get(0)?,
                    detected_at: r.get(1)?,
                    kind: r.get(2)?,
                    document_len: document_len as u64,
                    buffer_len: buffer_len.map(|l| l as u64),
                    document_hash: r.get(5)?,
                    buffer_hash: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(DivergenceReport { count: count as u64, recent })
    }

    /// The connection, for tests that install a trigger to inject a fault.
    #[cfg(test)]
    pub(crate) fn conn_for_test(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write<'a>(path: &'a str, text: &'a str) -> BufferWrite<'a> {
        BufferWrite {
            path,
            buffer_id: b"id",
            context_id: b"ctx",
            text,
            base_hash: None,
            base_generation: Some(3),
            acknowledged: true,
        }
    }

    #[test]
    fn a_second_write_updates_text_and_keeps_the_dirty_spell_start() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.upsert(&write("/work/a", "one")).unwrap();
        let first = db.get("/work/a").unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        db.upsert(&write("/work/a", "two 改善")).unwrap();
        let second = db.get("/work/a").unwrap().unwrap();
        assert_eq!(second.text, "two 改善");
        assert_eq!(second.dirtied_at, first.dirtied_at);
        assert!(second.updated_at > first.updated_at);
    }

    #[test]
    fn an_unknown_base_hash_keeps_the_stored_one() {
        let db = BuffersDb::open_in_memory().unwrap();
        let mut w = write("/work/a", "one");
        w.base_hash = Some("blake3:abc");
        db.upsert(&w).unwrap();
        db.upsert(&write("/work/a", "two")).unwrap();
        assert_eq!(db.get("/work/a").unwrap().unwrap().base_hash.as_deref(), Some("blake3:abc"));
    }

    #[test]
    fn a_recovered_rewrite_is_unacknowledged_until_acknowledged() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.upsert(&write("/work/a", "one")).unwrap();
        assert!(db.get("/work/a").unwrap().unwrap().acked_at.is_some());
        db.rewrite_recovered(&write("/work/a", "one")).unwrap();
        assert_eq!(db.get("/work/a").unwrap().unwrap().acked_at, None);
        assert!(db.acknowledge("/work/a").unwrap());
        assert!(db.get("/work/a").unwrap().unwrap().acked_at.is_some());
        assert!(!db.acknowledge("/work/none").unwrap());
    }

    #[test]
    fn divergences_count_and_list_newest_first_without_text() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.record_divergence("/work/a", DivergenceKind::RowMissing, "doc", None).unwrap();
        db.record_divergence("/work/b", DivergenceKind::TextDiffers, "doc!", Some("buf")).unwrap();
        let report = db.divergences(10).unwrap();
        assert_eq!(report.count, 2);
        assert_eq!(report.recent[0].path, "/work/b");
        assert_eq!(report.recent[0].kind, "text_differs");
        assert_eq!(report.recent[0].document_len, 4);
        assert_eq!(report.recent[0].buffer_len, Some(3));
        assert_eq!(report.recent[0].document_hash, text_hash("doc!"));
        assert_eq!(report.recent[0].buffer_hash, Some(text_hash("buf")));
        assert_eq!(report.recent[1].kind, "row_missing");
        assert_eq!(report.recent[1].buffer_len, None);
        assert_eq!(db.divergences(1).unwrap().recent.len(), 1);
    }

    #[test]
    fn a_newer_schema_version_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffers.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version = 99;")
            .unwrap();
        assert!(BuffersDb::open(&path).is_err());
    }
}
