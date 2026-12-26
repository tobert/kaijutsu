use super::super::*;

/// A `kernel.db` at the floor, with rows in every table.
const FLOOR: &str = include_str!("floor.sql");

/// Make the database `sql` describes, in WAL mode as a server leaves it.
fn load(path: &Path, sql: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    conn.execute_batch(sql).unwrap();
}

fn strings(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

fn tables(conn: &Connection) -> Vec<String> {
    strings(conn, "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
}

/// The database as SQL: tables, then rows, then indexes, triggers and views.
fn dump(conn: &Connection) -> String {
    let objects = |of: &str| {
        strings(conn, &format!("SELECT sql || ';' FROM sqlite_master WHERE type {of} AND sql IS NOT NULL
                                AND name NOT LIKE 'sqlite_%' ORDER BY name"))
    };
    let mut out = vec!["PRAGMA foreign_keys = OFF;".to_string(), "PRAGMA ignore_check_constraints = ON;".to_string()];
    out.extend(objects("= 'table'"));
    for table in tables(conn) {
        let columns = strings(conn, &format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"));
        let values = columns.iter().map(|c| format!("quote(\"{c}\")")).collect::<Vec<_>>().join(" || ', ' || ");
        out.extend(strings(
            conn,
            &format!("SELECT 'INSERT INTO {table} VALUES(' || {values} || ');' FROM \"{table}\" ORDER BY 1"),
        ));
    }
    out.extend(objects("!= 'table'"));
    out.push("PRAGMA ignore_check_constraints = OFF;".to_string());
    out.push("PRAGMA foreign_keys = ON;".to_string());
    out.join("\n") + "\n"
}

/// The column a foreign key leads back to, so a child row names a parent row.
fn source_column(conn: &Connection, table: &str, column: &str) -> String {
    let parent: Option<(String, String)> = conn
        .query_row(
            &format!(
                "SELECT f.\"table\", COALESCE(f.\"to\", (SELECT name FROM pragma_table_info(f.\"table\") WHERE pk = f.seq + 1))
                 FROM pragma_foreign_key_list('{table}') f WHERE f.\"from\" = ?1"
            ),
            [column],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap();
    match parent {
        Some((parent_table, parent_column)) if parent_table != table => source_column(conn, &parent_table, &parent_column),
        _ => column.to_string(),
    }
}

/// Put two rows in every table that has none. The values only have to be
/// there to be kept, so constraints and triggers are off while they go in.
fn fill(conn: &Connection) {
    let triggers = strings(conn, "SELECT sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name");
    for name in strings(conn, "SELECT name FROM sqlite_master WHERE type = 'trigger'") {
        conn.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
    }
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;").unwrap();
    for table in tables(conn) {
        let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM \"{table}\""), [], |r| r.get(0)).unwrap();
        if count > 0 {
            continue;
        }
        let columns: Vec<(String, String)> = conn
            .prepare(&format!("SELECT name, upper(type) FROM pragma_table_info('{table}') ORDER BY cid"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for row in 1..=2 {
            let values = columns
                .iter()
                .map(|(name, kind)| match kind.as_str() {
                    "BLOB" => format!("X'{}'", format!("{row:02x}").repeat(16)),
                    "INTEGER" => row.to_string(),
                    "REAL" => "0.5".to_string(),
                    _ => format!("'{}-{row}'", source_column(conn, &table, name)),
                })
                .collect::<Vec<_>>()
                .join(", ");
            conn.execute_batch(&format!("INSERT INTO \"{table}\" VALUES ({values})")).unwrap();
        }
    }
    for sql in triggers {
        conn.execute_batch(&sql).unwrap();
    }
}

/// Write `floor.sql` again from what this build creates:
/// `cargo test -p kaijutsu-kernel --lib -- --ignored regenerate_floor_fixture`.
/// Run it when a migration lands below the floor.
#[test]
#[ignore = "writes floor.sql"]
fn regenerate_floor_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    drop(KernelDb::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    fill(&conn);
    assert!(strings(&conn, "SELECT \"table\" FROM pragma_foreign_key_check").is_empty(), "the rows are consistent");
    // One open settles what an open repairs in rows like these.
    drop(conn);
    drop(KernelDb::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/kernel_db/floor/floor.sql");
    std::fs::write(out, dump(&conn)).unwrap();
}

/// The dump without the ledger's change generation, which every open raises.
fn kept(conn: &Connection) -> String {
    dump(conn).lines().filter(|l| !l.starts_with("INSERT INTO ledger_generation ")).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_database_at_the_floor_opens_unchanged() {
    for (name, sql) in [("floor", FLOOR), ("upgraded", include_str!("floor_upgraded.sql"))] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        load(&path, sql);
        let before = kept(&Connection::open(&path).unwrap());
        for _ in 0..2 {
            drop(KernelDb::open(&path).unwrap());
            let after = kept(&Connection::open(&path).unwrap());
            let gone: Vec<&str> = before.lines().filter(|l| !after.lines().any(|a| a == *l)).collect();
            let new: Vec<&str> = after.lines().filter(|l| !before.lines().any(|b| b == *l)).collect();
            assert!(after == before, "{name}\ngone: {gone:#?}\nnew: {new:#?}");
        }
    }
}

/// The samples of `below.tsv`, by file name.
const BELOW: &[(&str, &str)] = &[
    ("missing_marker.sql", include_str!("below/missing_marker.sql")),
    ("legacy_table.sql", include_str!("below/legacy_table.sql")),
    ("legacy_column.sql", include_str!("below/legacy_column.sql")),
    ("missing_column.sql", include_str!("below/missing_column.sql")),
    ("old_check.sql", include_str!("below/old_check.sql")),
    ("old_database.sql", include_str!("below/old_database.sql")),
];

/// `(file, whether it changes floor.sql, the reason it is refused for)`.
fn below() -> Vec<(&'static str, String, &'static str)> {
    let samples: Vec<_> = include_str!("below.tsv")
        .lines()
        .map(|line| {
            let mut fields = line.split('\t');
            let (file, base, reason) = (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
            let delta = BELOW.iter().find(|(name, _)| *name == file).expect("a listed sample").1;
            let sql = if base == "floor" { format!("{FLOOR}\n{delta}") } else { delta.to_string() };
            (file, sql, reason)
        })
        .collect();
    assert_eq!(samples.len(), BELOW.len(), "every sample is listed");
    samples
}

/// The database file and, where there is one, its write-ahead log.
fn bytes(path: &Path) -> (Vec<u8>, Vec<u8>) {
    let wal = path.with_file_name("kernel.db-wal");
    (std::fs::read(path).unwrap(), std::fs::read(wal).unwrap_or_default())
}

/// Nothing but the database and SQLite's own two files beside it.
fn assert_no_copy_was_made(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(["kernel.db", "kernel.db-wal", "kernel.db-shm"].contains(&name.as_str()), "{name}");
    }
}

fn refusal(path: &Path) -> String {
    match KernelDb::open(path) {
        Ok(_) => panic!("opened a database below the floor"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_database_below_the_floor_is_refused_and_left_alone() {
    for (name, sql, reason) in below() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        load(&path, &sql);
        let before = bytes(&path);
        let error = refusal(&path);
        assert!(error.contains(reason), "{name}: {error}");
        assert!(error.contains(super::LAST_MIGRATING_COMMIT), "{name}: {error}");
        assert!(bytes(&path) == before, "{name}: the refused database changed");
        assert_no_copy_was_made(dir.path());
    }
}

/// A server that died leaves its last writes in the write-ahead log; a
/// refusal moves none of them into the database file.
#[test]
fn a_refusal_leaves_an_unfinished_log_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    load(&path, FLOOR);
    let writer = Connection::open(&path).unwrap();
    writer.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true).unwrap();
    writer.execute_batch("DELETE FROM kernel_migrations WHERE name = 'schema-floor-v1'").unwrap();
    drop(writer);
    let before = bytes(&path);
    assert!(!before.1.is_empty(), "the delete is in the log");
    assert!(refusal(&path).contains("schema-floor-v1"));
    assert!(bytes(&path) == before);
}

#[test]
fn a_new_database_is_at_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    std::fs::write(&path, b"").unwrap();
    drop(KernelDb::open(&path).unwrap());
    drop(KernelDb::open(&path).unwrap());
    let markers = strings(&Connection::open(&path).unwrap(), "SELECT name FROM kernel_migrations WHERE name = 'schema-floor-v1'");
    assert_eq!(markers.len(), 1);
}

/// The rc reseed check reads the database without opening it for writing, and
/// holds it to the same floor.
#[test]
fn reading_rc_directories_refuses_a_database_below_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    load(&path, &format!("{FLOOR}\n{}", BELOW[0].1));
    let error = KernelDb::character_rc_dirs(&path).unwrap_err().to_string();
    assert!(error.contains("schema-floor-v1"), "{error}");
}

/// The operator check reads the rules this module reads.
#[test]
fn the_operator_script_shares_the_floor_definition() {
    let script = include_str!("../../../../../contrib/check-schema-floor.sh");
    assert!(script.contains("crates/kaijutsu-kernel/src/kernel_db/floor/check.sql"));
    assert!(script.contains(super::FLOOR_MARKER));
    assert!(script.contains(super::LAST_MIGRATING_COMMIT));
}

#[test]
fn rc_directories_list_live_characters_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    {
        let db = KernelDb::open(&path).unwrap();
        let [_, gone] = seed_characters(&db, &["kept", "gone"])[..] else { unreachable!() };
        db.retire_character(gone, 1).unwrap();
    }
    let rows = KernelDb::character_rc_dirs(&path).unwrap();
    assert!(rows.contains(&("kept".to_string(), Some("coder".to_string()))), "{rows:?}");
    assert!(!rows.iter().any(|(name, _)| name == "gone"), "{rows:?}");
}
