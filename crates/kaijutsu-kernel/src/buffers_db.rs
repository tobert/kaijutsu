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

/// The most text one `file_buffers` row stores. A larger buffer keeps its
/// length and hash in the row and no text: the row is a second copy that
/// recovery repairs, so a whole-file rewrite on every edit of a very large
/// buffer would cost more in write amplification and database size than the
/// copy is worth. The file document still holds such a buffer's text.
pub const ROW_TEXT_LIMIT: usize = 4 * 1024 * 1024;

const SCHEMA: &str = "
-- One row per path with unsaved text, a second copy of what the file's
-- document and its `dirty_file_buffers` marker already recover. `text` is
-- the whole current buffer, rewritten on every recorded change, and NULL
-- when the buffer is longer than the row limit; `text_len` (bytes) and
-- `text_hash` (content hash) always describe the buffer. `base_hash` is the
-- content hash of the disk bytes the buffer was loaded from, NULL when they
-- were not known.
CREATE TABLE IF NOT EXISTS file_buffers (
    path            TEXT    NOT NULL PRIMARY KEY,
    buffer_id       BLOB    NOT NULL,
    base_hash       TEXT,
    base_generation INTEGER,
    text            TEXT,
    text_len        INTEGER NOT NULL,
    text_hash       TEXT    NOT NULL,
    owner           BLOB,
    context_id      BLOB,
    dirtied_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

-- One row per (path, kind) where a recovery found the row and the file
-- document disagreeing. `kind` is `row_missing` or `text_differs`. A repeat
-- of the same difference raises `seen_count` and `last_seen_at`. Lengths are
-- in bytes; hashes are content hashes of the latest sighting. The text itself
-- is never stored here.
CREATE TABLE IF NOT EXISTS file_buffer_divergences (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    path           TEXT    NOT NULL,
    kind           TEXT    NOT NULL,
    detected_at    INTEGER NOT NULL,
    last_seen_at   INTEGER NOT NULL,
    seen_count     INTEGER NOT NULL,
    document_len   INTEGER NOT NULL,
    buffer_len     INTEGER,
    document_hash  TEXT    NOT NULL,
    buffer_hash    TEXT,
    UNIQUE (path, kind)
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
    /// The row's text (or, for an oversize buffer, its length or hash) differs
    /// from the document's.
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

/// One `file_buffers` row. `Debug` prints lengths and hashes, never text.
#[derive(Clone, PartialEq, Eq)]
pub struct BufferRow {
    pub path: String,
    pub buffer_id: Vec<u8>,
    pub base_hash: Option<String>,
    pub base_generation: Option<u64>,
    /// `None` for a buffer over [`ROW_TEXT_LIMIT`].
    pub text: Option<String>,
    pub text_len: u64,
    pub text_hash: String,
    pub owner: Option<Vec<u8>>,
    pub context_id: Option<Vec<u8>>,
    pub dirtied_at: i64,
    pub updated_at: i64,
}

impl std::fmt::Debug for BufferRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferRow")
            .field("path", &self.path)
            .field("has_text", &self.text.is_some())
            .field("text_len", &self.text_len)
            .field("text_hash", &self.text_hash)
            .field("base_hash", &self.base_hash)
            .field("base_generation", &self.base_generation)
            .field("dirtied_at", &self.dirtied_at)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
}

/// What a caller supplies to record a buffer's current text.
pub struct BufferWrite<'a> {
    pub path: &'a str,
    pub buffer_id: &'a [u8],
    pub context_id: &'a [u8],
    pub text: &'a str,
    /// `text_hash(text)`, computed once by the caller.
    pub text_hash: &'a str,
    /// Hash of the disk bytes the buffer was loaded from. `None` keeps the
    /// stored value, so a recovered buffer does not forget its base.
    pub base_hash: Option<&'a str>,
    pub base_generation: Option<u64>,
}

/// One row of `file_buffer_divergences`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    pub path: String,
    pub kind: String,
    pub detected_at: i64,
    pub last_seen_at: i64,
    pub seen_count: u64,
    pub document_len: u64,
    pub buffer_len: Option<u64>,
    pub document_hash: String,
    pub buffer_hash: Option<String>,
}

/// The number of divergence rows and the most recent, newest first.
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
    /// `kernel.db`. The error names the path and, for a version mismatch,
    /// both versions.
    pub fn open(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let conn = Connection::open(path).map_err(|e| format!("cannot open {shown}: {e}"))?;
        Self::init(conn).map_err(|e| format!("{shown}: {e}"))
    }

    /// A private in-memory database, for a cache that has no `kernel.db`
    /// file to sit beside. It is never shared between handles.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("cannot open an in-memory buffers db: {e}"))?;
        Self::init(conn).map_err(|e| format!("in-memory buffers db: {e}"))
    }

    fn init(conn: Connection) -> Result<Self, String> {
        // The timeout first, so the statements below wait on a writer instead
        // of failing; the version check next, so nothing writes to a file
        // this build does not understand.
        conn.busy_timeout(std::time::Duration::from_millis(5000)).map_err(|e| e.to_string())?;
        let found: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| format!("cannot read the schema version (not a SQLite database?): {e}"))?;
        if found > SCHEMA_VERSION {
            return Err(format!(
                "schema version {found} is newer than the {SCHEMA_VERSION} this build understands"
            ));
        }
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 67108864;",
        )
        .map_err(|e| e.to_string())?;
        conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        if found < SCHEMA_VERSION {
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self { conn })
    }

    /// Record `w.text` as the current unsaved text of `w.path`. A text over
    /// [`ROW_TEXT_LIMIT`] is stored as NULL with its length and hash. Returns
    /// whether the text was left out. A new row starts a dirty spell; a later
    /// write leaves `dirtied_at` alone.
    pub fn upsert(&self, w: &BufferWrite<'_>) -> BuffersDbResult<bool> {
        let now = now_millis();
        let oversize = w.text.len() > ROW_TEXT_LIMIT;
        let stored = (!oversize).then_some(w.text);
        self.conn.execute(
            "INSERT INTO file_buffers
                (path, buffer_id, base_hash, base_generation, text, text_len, text_hash,
                 context_id, dirtied_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(path) DO UPDATE SET
                buffer_id = excluded.buffer_id,
                base_hash = COALESCE(excluded.base_hash, file_buffers.base_hash),
                base_generation = excluded.base_generation,
                text = excluded.text,
                text_len = excluded.text_len,
                text_hash = excluded.text_hash,
                context_id = excluded.context_id,
                updated_at = excluded.updated_at",
            params![
                w.path,
                w.buffer_id,
                w.base_hash,
                w.base_generation.map(|g| g as i64),
                stored,
                w.text.len() as i64,
                w.text_hash,
                w.context_id,
                now,
            ],
        )?;
        Ok(oversize)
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
                "SELECT path, buffer_id, base_hash, base_generation, text, text_len, text_hash,
                        owner, context_id, dirtied_at, updated_at
                 FROM file_buffers WHERE path = ?1",
                params![path],
                |r| {
                    let generation: Option<i64> = r.get(3)?;
                    let text_len: i64 = r.get(5)?;
                    Ok(BufferRow {
                        path: r.get(0)?,
                        buffer_id: r.get(1)?,
                        base_hash: r.get(2)?,
                        base_generation: generation.map(|g| g as u64),
                        text: r.get(4)?,
                        text_len: text_len as u64,
                        text_hash: r.get(6)?,
                        owner: r.get(7)?,
                        context_id: r.get(8)?,
                        dirtied_at: r.get(9)?,
                        updated_at: r.get(10)?,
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

    /// Delete every row whose path is not in `keep`; returns how many.
    pub fn delete_except(&self, keep: &std::collections::HashSet<String>) -> BuffersDbResult<usize> {
        let mut deleted = 0;
        for path in self.list_paths()? {
            if !keep.contains(&path) {
                deleted += self.conn.execute("DELETE FROM file_buffers WHERE path = ?1", params![path])?;
            }
        }
        Ok(deleted)
    }

    /// Record that a recovery found `kind` between the row and the document.
    /// A repeat of the same (path, kind) raises `seen_count` instead of
    /// adding a row.
    pub fn record_divergence(
        &self,
        path: &str,
        kind: DivergenceKind,
        document_len: u64,
        document_hash: &str,
        buffer_len: Option<u64>,
        buffer_hash: Option<&str>,
    ) -> BuffersDbResult<()> {
        let now = now_millis();
        self.conn.execute(
            "INSERT INTO file_buffer_divergences
                (path, kind, detected_at, last_seen_at, seen_count,
                 document_len, buffer_len, document_hash, buffer_hash)
             VALUES (?1, ?2, ?3, ?3, 1, ?4, ?5, ?6, ?7)
             ON CONFLICT(path, kind) DO UPDATE SET
                last_seen_at = excluded.last_seen_at,
                seen_count = file_buffer_divergences.seen_count + 1,
                document_len = excluded.document_len,
                buffer_len = excluded.buffer_len,
                document_hash = excluded.document_hash,
                buffer_hash = excluded.buffer_hash",
            params![
                path,
                kind.as_str(),
                now,
                document_len as i64,
                buffer_len.map(|l| l as i64),
                document_hash,
                buffer_hash,
            ],
        )?;
        Ok(())
    }

    /// How many divergence rows exist, and the newest `limit` of them.
    pub fn divergences(&self, limit: usize) -> BuffersDbResult<DivergenceReport> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM file_buffer_divergences", [], |r| r.get(0))?;
        let mut stmt = self.conn.prepare(
            "SELECT path, kind, detected_at, last_seen_at, seen_count,
                    document_len, buffer_len, document_hash, buffer_hash
             FROM file_buffer_divergences ORDER BY last_seen_at DESC, id DESC LIMIT ?1",
        )?;
        let recent = stmt
            .query_map(params![limit as i64], |r| {
                let seen: i64 = r.get(4)?;
                let document_len: i64 = r.get(5)?;
                let buffer_len: Option<i64> = r.get(6)?;
                Ok(Divergence {
                    path: r.get(0)?,
                    kind: r.get(1)?,
                    detected_at: r.get(2)?,
                    last_seen_at: r.get(3)?,
                    seen_count: seen as u64,
                    document_len: document_len as u64,
                    buffer_len: buffer_len.map(|l| l as u64),
                    document_hash: r.get(7)?,
                    buffer_hash: r.get(8)?,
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

    /// Rows changed by this connection so far, to show a call wrote nothing.
    #[cfg(test)]
    pub(crate) fn total_changes_for_test(&self) -> u64 {
        self.conn.total_changes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write<'a>(path: &'a str, text: &'a str, hash: &'a str) -> BufferWrite<'a> {
        BufferWrite {
            path,
            buffer_id: b"id",
            context_id: b"ctx",
            text,
            text_hash: hash,
            base_hash: None,
            base_generation: Some(3),
        }
    }

    #[test]
    fn a_second_write_updates_text_and_keeps_the_dirty_spell_start() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.upsert(&write("/work/a", "one", &text_hash("one"))).unwrap();
        let first = db.get("/work/a").unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        db.upsert(&write("/work/a", "two 改善", &text_hash("two 改善"))).unwrap();
        let second = db.get("/work/a").unwrap().unwrap();
        assert_eq!(second.text.as_deref(), Some("two 改善"));
        assert_eq!(second.text_len, "two 改善".len() as u64);
        assert_eq!(second.dirtied_at, first.dirtied_at);
        assert!(second.updated_at > first.updated_at);
    }

    #[test]
    fn an_unknown_base_hash_keeps_the_stored_one() {
        let db = BuffersDb::open_in_memory().unwrap();
        let mut w = write("/work/a", "one", "h1");
        w.base_hash = Some("blake3:abc");
        db.upsert(&w).unwrap();
        db.upsert(&write("/work/a", "two", "h2")).unwrap();
        assert_eq!(db.get("/work/a").unwrap().unwrap().base_hash.as_deref(), Some("blake3:abc"));
    }

    #[test]
    fn a_text_over_the_limit_keeps_its_length_and_hash_and_no_text() {
        let db = BuffersDb::open_in_memory().unwrap();
        let big = "x".repeat(ROW_TEXT_LIMIT + 1);
        let hash = text_hash(&big);
        assert!(db.upsert(&write("/work/big", &big, &hash)).unwrap());
        let row = db.get("/work/big").unwrap().unwrap();
        assert_eq!(row.text, None);
        assert_eq!(row.text_len, big.len() as u64);
        assert_eq!(row.text_hash, hash);
        let at_limit = "y".repeat(ROW_TEXT_LIMIT);
        assert!(!db.upsert(&write("/work/big", &at_limit, &text_hash(&at_limit))).unwrap());
        assert!(db.get("/work/big").unwrap().unwrap().text.is_some());
    }

    #[test]
    fn debug_prints_lengths_and_hashes_and_never_the_text() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.upsert(&write("/work/a", "SECRET-TEXT", &text_hash("SECRET-TEXT"))).unwrap();
        let row = db.get("/work/a").unwrap().unwrap();
        let shown = format!("{row:?} {row:#?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("text_len") && shown.contains(&text_hash("SECRET-TEXT")), "{shown}");
    }

    #[test]
    fn a_repeated_divergence_is_one_row_with_a_count() {
        let db = BuffersDb::open_in_memory().unwrap();
        db.record_divergence("/work/a", DivergenceKind::RowMissing, 3, "dh", None, None).unwrap();
        db.record_divergence("/work/a", DivergenceKind::RowMissing, 4, "dh2", None, None).unwrap();
        db.record_divergence("/work/a", DivergenceKind::TextDiffers, 4, "dh2", Some(3), Some("bh")).unwrap();
        let report = db.divergences(10).unwrap();
        assert_eq!(report.count, 2);
        let missing = report.recent.iter().find(|d| d.kind == "row_missing").unwrap();
        assert_eq!(missing.seen_count, 2);
        assert_eq!(missing.document_len, 4);
        assert_eq!(db.divergences(1).unwrap().recent.len(), 1);
    }

    #[test]
    fn delete_except_removes_rows_outside_the_kept_set() {
        let db = BuffersDb::open_in_memory().unwrap();
        for p in ["/work/a", "/work/b", "/work/c"] {
            db.upsert(&write(p, "t", "h")).unwrap();
        }
        let keep = std::collections::HashSet::from(["/work/b".to_string()]);
        assert_eq!(db.delete_except(&keep).unwrap(), 2);
        assert_eq!(db.list_paths().unwrap(), ["/work/b"]);
    }

    #[test]
    fn a_newer_schema_version_refuses_to_open_and_names_both_versions_and_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffers.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version = 99;")
            .unwrap();
        let err = BuffersDb::open(&path).err().expect("must refuse");
        assert!(err.contains("99") && err.contains("1") && err.contains("buffers.db"), "{err}");
    }

    #[test]
    fn a_file_that_is_not_a_database_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffers.db");
        std::fs::write(&path, b"this is not a sqlite database, it is just a long enough run of bytes to look like a header").unwrap();
        let err = BuffersDb::open(&path).err().expect("must refuse");
        assert!(err.contains("buffers.db"), "{err}");
        assert!(std::fs::read(&path).unwrap().starts_with(b"this is not"));
    }
}
