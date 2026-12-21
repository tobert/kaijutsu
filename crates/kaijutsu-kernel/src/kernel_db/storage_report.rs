//! How big the kernel database is and where the bytes are.
//!
//! Two questions with very different costs. The size of the file is two
//! pragmas and is cheap enough for every `kj system status`. The size of each
//! table needs SQLite's `dbstat` virtual table, which reads every page of the
//! file: seconds on a multi-gigabyte database and a lot of cache churn. That
//! scan therefore never runs on the shared connection. [`scan_tables`] opens
//! its own read-only connection to the same file, so the kernel's write path
//! and the DB mutex are not held while it reads; WAL mode lets that reader
//! run beside the writer.

use super::*;

/// The cheap numbers: what the file is, read from the header and the WAL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageSummary {
    /// `page_count * page_size`: the main database file's logical size.
    pub file_bytes: u64,
    pub page_size: u64,
    /// Pages on the freelist: space the file holds but no table uses.
    pub freelist_pages: u64,
    /// Size of the `-wal` file beside the database, if there is one.
    pub wal_bytes: Option<u64>,
    /// The file path, or `None` for an in-memory database. A table scan
    /// needs it.
    pub path: Option<std::path::PathBuf>,
}

impl StorageSummary {
    pub fn freelist_bytes(&self) -> u64 {
        self.freelist_pages * self.page_size
    }
}

/// One table with its indexes folded in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSize {
    pub name: String,
    /// Bytes of pages the table and its indexes occupy. `None` when the scan
    /// fell back to row counts and the page cost is not known.
    pub bytes: Option<u64>,
    /// Row count; only the fallback fills it, because counting rows in a big
    /// table is itself a full scan.
    pub rows: Option<u64>,
}

/// How a table list was produced, so a reader can tell "no big tables" from
/// "this build cannot measure them".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMethod {
    /// `dbstat`: exact page bytes per table.
    Dbstat,
    /// No `dbstat` in this SQLite build: row counts of [`FALLBACK_TABLES`].
    RowCounts,
}

impl ScanMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dbstat => "dbstat",
            Self::RowCounts => "row_counts",
        }
    }
}

/// Tables counted when `dbstat` is missing. These are the ones that have
/// held most of the file.
pub const FALLBACK_TABLES: &[&str] = &["oplog", "doc_snapshots", "documents"];

impl KernelDb {
    /// File size, freelist and WAL size. Three pragmas and a `stat`; safe on
    /// the shared connection at any time.
    pub fn storage_summary(&self) -> KernelDbResult<StorageSummary> {
        let page_count: i64 = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let page_size: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let freelist: i64 = self.conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let path = self.conn.path().filter(|p| !p.is_empty()).map(std::path::PathBuf::from);
        let wal_bytes = path.as_ref().and_then(|p| {
            let mut wal = p.clone().into_os_string();
            wal.push("-wal");
            std::fs::metadata(wal).ok().map(|m| m.len())
        });
        Ok(StorageSummary {
            file_bytes: page_count.max(0) as u64 * page_size.max(0) as u64,
            page_size: page_size.max(0) as u64,
            freelist_pages: freelist.max(0) as u64,
            wal_bytes,
            path,
        })
    }
}

fn has_dbstat(conn: &Connection) -> KernelDbResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_module_list WHERE name = 'dbstat')",
        [],
        |r| r.get(0),
    )?)
}

/// The `limit` largest tables of the database at `path`, indexes included in
/// their table's total, biggest first.
///
/// Reads every page of the file when `dbstat` is available, so call it off
/// the beat path and without the shared DB lock; it opens its own read-only
/// connection. Without `dbstat` it counts rows in [`FALLBACK_TABLES`], which
/// is cheaper only because it looks at fewer tables.
pub fn scan_tables(path: &Path, limit: usize) -> KernelDbResult<(ScanMethod, Vec<TableSize>)> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    scan_tables_on(&conn, limit, true)
}

fn scan_tables_on(conn: &Connection, limit: usize, allow_dbstat: bool) -> KernelDbResult<(ScanMethod, Vec<TableSize>)> {
    if allow_dbstat && has_dbstat(conn)? {
        // An index's pages belong to its table; internal names such as
        // `sqlite_schema` have no row of their own and keep their own name.
        let mut stmt = conn.prepare(
            "SELECT COALESCE(s.tbl_name, d.name) AS owner, SUM(d.pgsize) AS bytes \
             FROM dbstat d LEFT JOIN sqlite_schema s ON s.name = d.name \
             GROUP BY owner ORDER BY bytes DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit as i64], |r| {
                Ok(TableSize { name: r.get(0)?, bytes: Some(r.get::<_, i64>(1)? as u64), rows: None })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        return Ok((ScanMethod::Dbstat, rows));
    }
    let mut out = Vec::new();
    for table in FALLBACK_TABLES {
        // Names come from the constant above, never from a caller.
        let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| r.get(0))?;
        out.push(TableSize { name: (*table).to_string(), bytes: None, rows: Some(count as u64) });
    }
    out.sort_by(|a, b| b.rows.cmp(&a.rows));
    out.truncate(limit);
    Ok((ScanMethod::RowCounts, out))
}

/// Binary megabytes with one decimal, or GiB past a thousand of them.
pub fn human_bytes(n: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let mib = n as f64 / MIB;
    if mib >= 1024.0 { format!("{:.1} GiB", mib / 1024.0) } else { format!("{mib:.1} MiB") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with_rows() -> KernelDb {
        let db = KernelDb::temporary().unwrap();
        db.conn.execute_batch("CREATE TABLE bulk (x BLOB); CREATE INDEX bulk_x ON bulk(x);").unwrap();
        for _ in 0..200 {
            db.conn.execute("INSERT INTO bulk VALUES (zeroblob(4096))", []).unwrap();
        }
        db
    }

    #[test]
    fn summary_reports_file_size_and_path() {
        let db = db_with_rows();
        let s = db.storage_summary().unwrap();
        assert!(s.file_bytes >= 200 * 4096, "{s:?}");
        assert_eq!(s.file_bytes % s.page_size, 0);
        assert!(s.path.is_some());
    }

    #[test]
    fn dbstat_is_in_this_build_and_ranks_the_big_table_first() {
        let db = db_with_rows();
        let path = db.storage_summary().unwrap().path.unwrap();
        let started = std::time::Instant::now();
        let (method, tables) = scan_tables(&path, 5).unwrap();
        eprintln!("storage scan of {} bytes took {:?}", db.storage_summary().unwrap().file_bytes, started.elapsed());
        assert_eq!(method, ScanMethod::Dbstat, "bundled SQLite lacks dbstat");
        assert_eq!(tables[0].name, "bulk", "{tables:?}");
        assert!(tables[0].bytes.unwrap() >= 200 * 4096);
        assert!(tables.len() <= 5);
    }

    #[test]
    fn fallback_counts_rows_of_the_named_tables() {
        let db = KernelDb::temporary().unwrap();
        let (method, tables) = scan_tables_on(&db.conn, 5, false).unwrap();
        assert_eq!(method, ScanMethod::RowCounts);
        let names: Vec<_> = tables.iter().map(|t| t.name.as_str()).collect();
        for t in FALLBACK_TABLES {
            assert!(names.contains(t), "{names:?}");
        }
        assert!(tables.iter().all(|t| t.bytes.is_none() && t.rows.is_some()));
    }
}
