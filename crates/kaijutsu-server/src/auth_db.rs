//! SQLite-backed SSH public key keyring (`auth.db`).
//!
//! Resolves SSH key fingerprints to `PrincipalId` and stores bare `principals`
//! bookkeeping rows; character names live in `kernel.db` (`docs/character.md`).

use kaijutsu_types::PrincipalId;
use rusqlite::{Connection, Result as SqliteResult, params};
use russh::keys::ssh_key::{self, HashAlg};
use std::fs;
use std::path::Path;

/// Database handle for authentication.
pub struct AuthDb {
    conn: Connection,
    /// Owns the throwaway directory a `temporary()` database was opened
    /// under; `None` for every `open()`. Held only for its `Drop` — removing
    /// the directory (and the `.db` file inside it) once nothing can reach
    /// this handle anymore.
    _temp_dir: Option<tempfile::TempDir>,
}

/// What a key is for. Only a [`KeyRole::User`] key may approve console assist
/// proposals; the role is set offline on the host and never by an RPC or a
/// `kj` verb, so a session cannot promote its own key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRole {
    /// A person's own key; may drive console assist.
    User,
    /// A key handed to a bridge or tool (an MCP seat) for one purpose.
    SpecializedMcp,
    /// Not classified. Every key bound without a role, and every key after a
    /// rebind, is this.
    Unknown,
}

impl KeyRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::SpecializedMcp => "specialized_mcp",
            Self::Unknown => "unknown",
        }
    }

    /// Parses the stored spelling and the CLI's `specialized-mcp`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(Self::User),
            "specialized_mcp" | "specialized-mcp" => Some(Self::SpecializedMcp),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// An SSH public key record (DB columns not on the resolved principal).
#[derive(Debug, Clone)]
pub struct SshKeyRecord {
    pub fingerprint: String,
    pub principal_id: PrincipalId,
    pub key_type: String,
    pub key_blob: Vec<u8>,
    pub comment: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub role: KeyRole,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS principals (
    id BLOB NOT NULL PRIMARY KEY,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
);

CREATE TABLE IF NOT EXISTS credentials (
    fingerprint TEXT NOT NULL PRIMARY KEY,
    principal_id BLOB NOT NULL,
    kind TEXT NOT NULL DEFAULT 'ssh_key',
    key_type TEXT NOT NULL,
    key_blob BLOB NOT NULL,
    comment TEXT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_used_at INTEGER,
    role TEXT NOT NULL DEFAULT 'unknown' CHECK (role IN ('user', 'specialized_mcp', 'unknown'))
);
"#;

/// Adds `credentials.role` to a file written before roles existed. Existing
/// keys read back as `unknown`, and an older binary still reads the file
/// because every query names its columns.
const ADD_ROLE_COLUMN: &str = "ALTER TABLE credentials ADD COLUMN role TEXT NOT NULL DEFAULT 'unknown' \
     CHECK (role IN ('user', 'specialized_mcp', 'unknown'))";

impl AuthDb {
    /// Use WAL mode so `add-key` against a running server does not fail with
    /// `SQLITE_BUSY` during concurrent SSH authentication.
    fn init_connection(conn: &Connection) -> SqliteResult<()> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;",
        )?;
        Ok(())
    }

    /// `CREATE TABLE IF NOT EXISTS` leaves a pre-role `credentials` table as
    /// it was, so add the column when `PRAGMA table_info` does not list it.
    fn ensure_role_column(conn: &Connection) -> SqliteResult<()> {
        let mut stmt = conn.prepare("PRAGMA table_info(credentials)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get("name")?;
            if name == "role" {
                return Ok(());
            }
        }
        drop(rows);
        drop(stmt);
        conn.execute(ADD_ROLE_COLUMN, [])?;
        Ok(())
    }

    /// Open or create an auth database at the given path.
    pub fn open<P: AsRef<Path>>(path: P) -> SqliteResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        Self::init_connection(&conn)?;
        conn.execute_batch(SCHEMA)?;
        Self::ensure_role_column(&conn)?;
        Ok(Self {
            conn,
            _temp_dir: None,
        })
    }

    /// Open a file-backed database in a throwaway temp dir (deleted on drop).
    /// Also used in production as the fallback when no `--auth-db` path is
    /// configured, so it is not gated behind `cfg(test)`.
    pub fn temporary() -> SqliteResult<Self> {
        let dir = tempfile::tempdir().expect("create temporary auth db directory");
        let conn = Connection::open(dir.path().join("auth.db"))?;
        Self::init_connection(&conn)?;
        conn.execute_batch(SCHEMA)?;
        Self::ensure_role_column(&conn)?;
        Ok(Self {
            conn,
            _temp_dir: Some(dir),
        })
    }

    /// Default database path: ~/.local/share/kaijutsu/auth.db
    pub fn default_path() -> std::path::PathBuf {
        kaish_kernel::xdg_data_home()
            .join("kaijutsu")
            .join("auth.db")
    }

    // Authentication

    /// Look up a principal by SSH key fingerprint (ignores login username).
    pub fn authenticate(&self, fingerprint: &str) -> SqliteResult<Option<PrincipalId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT principal_id FROM credentials WHERE fingerprint = ?1")?;

        let mut rows = stmt.query(params![fingerprint])?;
        if let Some(row) = rows.next()? {
            let id_bytes: Vec<u8> = row.get(0)?;
            let id = PrincipalId::try_from_slice(&id_bytes).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Blob,
                    "invalid PrincipalId bytes".into(),
                )
            })?;
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    /// [`authenticate`](Self::authenticate) plus the key's role, read in the
    /// same statement.
    pub fn authenticate_with_role(&self, fingerprint: &str) -> SqliteResult<Option<(PrincipalId, KeyRole)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT principal_id, role FROM credentials WHERE fingerprint = ?1")?;
        let mut rows = stmt.query(params![fingerprint])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let id_bytes: Vec<u8> = row.get(0)?;
        let id = PrincipalId::try_from_slice(&id_bytes).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Blob,
                "invalid PrincipalId bytes".into(),
            )
        })?;
        let role: String = row.get(1)?;
        let role = KeyRole::parse(&role).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("unknown key role '{role}'").into(),
            )
        })?;
        Ok(Some((id, role)))
    }

    /// The role and principal now stored for `fingerprint`; `None` when the
    /// key is not bound. Callers that gate an action on a role read it here
    /// at the time of the action rather than caching it.
    pub fn role_for(&self, fingerprint: &str) -> SqliteResult<Option<(PrincipalId, KeyRole)>> {
        self.authenticate_with_role(fingerprint)
    }

    /// Set a bound key's role. Returns whether the key exists. Host-only: the
    /// offline CLI is the only caller.
    pub fn set_key_role(&self, fingerprint: &str, role: KeyRole) -> SqliteResult<bool> {
        let changed = self.conn.execute(
            "UPDATE credentials SET role = ?2 WHERE fingerprint = ?1",
            params![fingerprint, role.as_str()],
        )?;
        Ok(changed > 0)
    }

    /// Update last_used_at for a key (call after successful auth).
    pub fn update_last_used(&self, fingerprint: &str) -> SqliteResult<()> {
        self.conn.execute(
            "UPDATE credentials SET last_used_at = unixepoch() WHERE fingerprint = ?1",
            params![fingerprint],
        )?;
        Ok(())
    }

    // Principal bookkeeping

    /// Check if the database has any credential-holding principal.
    pub fn is_empty(&self) -> SqliteResult<bool> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM principals", [], |row| row.get(0))?;
        Ok(count == 0)
    }

    /// Insert a bare existence row if missing (no dependency on `kernel.db`).
    fn ensure_principal_row(&self, principal_id: PrincipalId) -> SqliteResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO principals (id) VALUES (?1)",
            params![principal_id.as_bytes().as_slice()],
        )?;
        Ok(())
    }

    // Legacy name migration: older `principals` tables carry `username`/`display_name`
    // with NOT NULL constraints that reject `ensure_principal_row`. Callers harvest
    // those names into `kernel.db` before dropping the columns (`docs/character.md`).

    /// True when `principals` still carries the legacy `username` column.
    pub fn has_legacy_names(&self) -> SqliteResult<bool> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(principals)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get("name")?;
            if name == "username" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every pre-melt principal's `(id, username)` pair. Fails loudly if
    /// `has_legacy_names` would return `false` — there is nothing to read.
    pub fn legacy_principal_names(&self) -> SqliteResult<Vec<(PrincipalId, String)>> {
        let mut stmt = self.conn.prepare("SELECT id, username FROM principals")?;
        let rows = stmt.query_map([], |row| {
            let id_bytes: Vec<u8> = row.get(0)?;
            let id = PrincipalId::try_from_slice(&id_bytes).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Blob,
                    "invalid PrincipalId bytes".into(),
                )
            })?;
            let username: String = row.get(1)?;
            Ok((id, username))
        })?;
        rows.collect()
    }

    /// Drop legacy `username`/`display_name` columns after harvesting into `kernel.db`.
    ///
    /// Rebuilds `principals` because SQLite `ALTER TABLE DROP COLUMN` refuses
    /// `UNIQUE` columns (`username`). Disables foreign keys during the rebuild so
    /// `DROP TABLE principals` does not trigger `ON DELETE CASCADE` on `credentials`.
    pub fn drop_legacy_name_columns(&self) -> SqliteResult<()> {
        self.conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             BEGIN;
             CREATE TABLE principals_new (
                 id BLOB NOT NULL PRIMARY KEY,
                 created_at INTEGER NOT NULL DEFAULT (unixepoch())
             );
             INSERT INTO principals_new (id, created_at) SELECT id, created_at FROM principals;
             DROP TABLE principals;
             ALTER TABLE principals_new RENAME TO principals;
             COMMIT;
             PRAGMA foreign_keys = ON;",
        )?;
        Ok(())
    }

    // SSH key management

    /// Bind a key to an existing `principal_id`. Errors if the fingerprint is already bound
    /// (use `rebind_key` to move an existing key).
    pub fn add_key(
        &self,
        principal_id: PrincipalId,
        key: &ssh_key::PublicKey,
        comment: Option<&str>,
    ) -> SqliteResult<String> {
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let key_type = key.algorithm().to_string();
        let key_blob = key.to_bytes().map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;

        self.ensure_principal_row(principal_id)?;
        self.conn.execute(
            "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, comment)
             VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5)",
            params![
                fingerprint,
                principal_id.as_bytes().as_slice(),
                key_type,
                key_blob,
                comment
            ],
        )?;
        Ok(fingerprint)
    }

    /// Move an already-bound key to a different principal — the deliberate
    /// counterpart to `add_key`'s refusal. Resets `last_used_at`: the key is
    /// now a fresh binding, and its prior use belonged to the old principal.
    /// The role resets to unknown for the same reason: a rebind is a new trust
    /// decision.
    pub fn rebind_key(
        &self,
        principal_id: PrincipalId,
        key: &ssh_key::PublicKey,
        comment: Option<&str>,
    ) -> SqliteResult<String> {
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let key_type = key.algorithm().to_string();
        let key_blob = key.to_bytes().map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;

        self.ensure_principal_row(principal_id)?;
        self.conn.execute(
            "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, comment, last_used_at)
             VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5, NULL)
             ON CONFLICT(fingerprint) DO UPDATE SET
                 principal_id = excluded.principal_id,
                 key_type = excluded.key_type,
                 key_blob = excluded.key_blob,
                 comment = excluded.comment,
                 last_used_at = NULL,
                 role = 'unknown'",
            params![
                fingerprint,
                principal_id.as_bytes().as_slice(),
                key_type,
                key_blob,
                comment
            ],
        )?;
        Ok(fingerprint)
    }

    /// List all keys for a principal.
    pub fn list_keys(&self, principal_id: PrincipalId) -> SqliteResult<Vec<SshKeyRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT fingerprint, principal_id, key_type, key_blob, comment, created_at, last_used_at, role
             FROM credentials WHERE principal_id = ?1 ORDER BY created_at",
        )?;

        let rows = stmt.query_map(params![principal_id.as_bytes().as_slice()], row_to_key)?;
        rows.collect()
    }

    /// List every key in the database, ordered by principal then age — the
    /// `list-keys` fingerprint-to-principal table. Resolving a principal to
    /// a character's name is the caller's job (`kernel.db`, not this file).
    pub fn list_all_keys(&self) -> SqliteResult<Vec<SshKeyRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT fingerprint, principal_id, key_type, key_blob, comment, created_at, last_used_at, role
             FROM credentials ORDER BY principal_id, created_at",
        )?;

        let rows = stmt.query_map([], row_to_key)?;
        rows.collect()
    }

    /// Remove a key by fingerprint.
    pub fn remove_key(&self, fingerprint: &str) -> SqliteResult<bool> {
        let deleted = self.conn.execute(
            "DELETE FROM credentials WHERE fingerprint = ?1",
            params![fingerprint],
        )?;
        Ok(deleted > 0)
    }

    /// Get a key by fingerprint — the pre-check `add-key` uses to refuse an
    /// already-bound fingerprint by name rather than a raw constraint error.
    pub fn get_key(&self, fingerprint: &str) -> SqliteResult<Option<SshKeyRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT fingerprint, principal_id, key_type, key_blob, comment, created_at, last_used_at, role
             FROM credentials WHERE fingerprint = ?1",
        )?;

        let mut rows = stmt.query(params![fingerprint])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_key(row)?))
        } else {
            Ok(None)
        }
    }
}

/// Extract an `SshKeyRecord` from a row with columns (fingerprint,
/// principal_id, key_type, key_blob, comment, created_at, last_used_at, role).
fn row_to_key(row: &rusqlite::Row<'_>) -> SqliteResult<SshKeyRecord> {
    let pid_bytes: Vec<u8> = row.get(1)?;
    let principal_id = PrincipalId::try_from_slice(&pid_bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Blob,
            "invalid PrincipalId".into(),
        )
    })?;
    Ok(SshKeyRecord {
        fingerprint: row.get(0)?,
        principal_id,
        key_type: row.get(2)?,
        key_blob: row.get(3)?,
        comment: row.get(4)?,
        created_at: row.get(5)?,
        last_used_at: row.get(6)?,
        role: {
            let role: String = row.get(7)?;
            KeyRole::parse(&role).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Text,
                    format!("unknown key role '{role}'").into(),
                )
            })?
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_key() -> ssh_key::PublicKey {
        let private = russh::keys::PrivateKey::random(
            &mut rand::rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        private.public_key().clone()
    }

    #[test]
    fn test_key_management() {
        let db = AuthDb::temporary().unwrap();
        let key = make_test_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let principal_id = PrincipalId::new();

        // Bind the key to an existing (already-minted) principal.
        let fp = db.add_key(principal_id, &key, Some("test@host")).unwrap();
        assert_eq!(fp, fingerprint);
        assert!(!db.is_empty().unwrap());

        // Authenticate.
        let authed = db.authenticate(&fingerprint).unwrap().unwrap();
        assert_eq!(authed, principal_id);

        // List keys.
        let keys = db.list_keys(principal_id).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].fingerprint, fingerprint);
        assert_eq!(keys[0].comment.as_deref(), Some("test@host"));

        // Update last used.
        db.update_last_used(&fingerprint).unwrap();
        let key_record = db.get_key(&fingerprint).unwrap().unwrap();
        assert!(key_record.last_used_at.is_some());

        // Remove key.
        assert!(db.remove_key(&fingerprint).unwrap());
        assert!(db.authenticate(&fingerprint).unwrap().is_none());
    }

    #[test]
    fn a_bound_key_authenticates_to_its_principal() {
        let db = AuthDb::temporary().unwrap();
        let key = make_test_key();
        let principal_id = PrincipalId::new();
        db.add_key(principal_id, &key, None).unwrap();

        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        assert_eq!(db.authenticate(&fingerprint).unwrap(), Some(principal_id));
    }

    #[test]
    fn test_multiple_keys_per_principal() {
        let db = AuthDb::temporary().unwrap();
        let principal_id = PrincipalId::new();

        let key1 = make_test_key();
        let key2 = make_test_key();

        db.add_key(principal_id, &key1, Some("laptop")).unwrap();
        db.add_key(principal_id, &key2, Some("desktop")).unwrap();

        let keys = db.list_keys(principal_id).unwrap();
        assert_eq!(keys.len(), 2);

        // Both keys should authenticate to the same principal.
        let fp1 = key1.fingerprint(HashAlg::Sha256).to_string();
        let fp2 = key2.fingerprint(HashAlg::Sha256).to_string();

        let p1 = db.authenticate(&fp1).unwrap().unwrap();
        let p2 = db.authenticate(&fp2).unwrap().unwrap();
        assert_eq!(p1, p2);
    }

    #[test]
    fn test_list_all_keys() {
        let db = AuthDb::temporary().unwrap();

        let key1 = make_test_key();
        let key2 = make_test_key();

        db.add_key(PrincipalId::new(), &key1, Some("user1@host")).unwrap();
        db.add_key(PrincipalId::new(), &key2, Some("user2@host")).unwrap();

        let all = db.list_all_keys().unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn adding_an_already_bound_key_refuses() {
        let db = AuthDb::temporary().unwrap();
        let key = make_test_key();
        let first = PrincipalId::new();
        let second = PrincipalId::new();

        db.add_key(first, &key, None).unwrap();
        let err = db.add_key(second, &key, None).unwrap_err();
        assert!(matches!(err, rusqlite::Error::SqliteFailure(_, _)), "got: {err}");

        // The original binding must be untouched.
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        assert_eq!(db.authenticate(&fingerprint).unwrap(), Some(first));
    }

    #[test]
    fn rebind_key_moves_the_binding() {
        let db = AuthDb::temporary().unwrap();
        let key = make_test_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let hajime = PrincipalId::new();
        let amy = PrincipalId::new();

        db.add_key(hajime, &key, Some("bootstrap")).unwrap();
        db.update_last_used(&fingerprint).unwrap();
        assert!(db.get_key(&fingerprint).unwrap().unwrap().last_used_at.is_some());

        db.rebind_key(amy, &key, Some("amy@zorak")).unwrap();

        assert_eq!(db.authenticate(&fingerprint).unwrap(), Some(amy));
        let rebound = db.get_key(&fingerprint).unwrap().unwrap();
        assert_eq!(rebound.comment.as_deref(), Some("amy@zorak"));
        assert!(rebound.last_used_at.is_none(), "a fresh binding has no prior use");

        assert_eq!(db.list_all_keys().unwrap().len(), 1);
    }

    /// The DDL before `credentials.role` existed.
    const PRE_ROLE_SCHEMA: &str = r#"
        CREATE TABLE principals (
            id BLOB NOT NULL PRIMARY KEY,
            created_at INTEGER NOT NULL DEFAULT (unixepoch())
        );
        CREATE TABLE credentials (
            fingerprint TEXT NOT NULL PRIMARY KEY,
            principal_id BLOB NOT NULL,
            kind TEXT NOT NULL DEFAULT 'ssh_key',
            key_type TEXT NOT NULL,
            key_blob BLOB NOT NULL,
            comment TEXT,
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            last_used_at INTEGER
        );
    "#;

    fn fp(key: &ssh_key::PublicKey) -> String {
        key.fingerprint(HashAlg::Sha256).to_string()
    }

    #[test]
    fn a_pre_role_file_reopens_with_every_key_unknown_and_nothing_else_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.db");
        let key = make_test_key();
        let principal = PrincipalId::new();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(PRE_ROLE_SCHEMA).unwrap();
            conn.execute("INSERT INTO principals (id) VALUES (?1)", params![principal.as_bytes().as_slice()]).unwrap();
            conn.execute(
                "INSERT INTO credentials (fingerprint, principal_id, key_type, key_blob, comment, last_used_at)
                 VALUES (?1, ?2, 'ssh-ed25519', ?3, 'old@host', 7)",
                params![fp(&key), principal.as_bytes().as_slice(), key.to_bytes().unwrap()],
            ).unwrap();
        }
        // Opening twice also proves the guarded ALTER does not run again.
        drop(AuthDb::open(&path).unwrap());
        let db = AuthDb::open(&path).unwrap();
        assert_eq!(db.authenticate_with_role(&fp(&key)).unwrap(), Some((principal, KeyRole::Unknown)));
        let record = db.get_key(&fp(&key)).unwrap().unwrap();
        assert_eq!(record.comment.as_deref(), Some("old@host"));
        assert_eq!(record.last_used_at, Some(7));
        assert_eq!(record.key_blob, key.to_bytes().unwrap());
        assert_eq!(db.list_all_keys().unwrap().len(), 1);
        // The CHECK came with the ALTER: a role outside the set is refused.
        let bad = db.conn.execute("UPDATE credentials SET role = 'root'", []);
        assert!(bad.is_err(), "the role CHECK must survive the ALTER path");
    }

    #[test]
    fn add_key_defaults_to_unknown_and_set_key_role_changes_only_that_key() {
        let db = AuthDb::temporary().unwrap();
        let principal = PrincipalId::new();
        let (a, b) = (make_test_key(), make_test_key());
        db.add_key(principal, &a, None).unwrap();
        db.add_key(principal, &b, None).unwrap();
        assert_eq!(db.role_for(&fp(&a)).unwrap(), Some((principal, KeyRole::Unknown)));

        assert!(db.set_key_role(&fp(&a), KeyRole::User).unwrap());
        assert_eq!(db.role_for(&fp(&a)).unwrap(), Some((principal, KeyRole::User)));
        assert_eq!(db.role_for(&fp(&b)).unwrap(), Some((principal, KeyRole::Unknown)));
        assert!(db.set_key_role(&fp(&a), KeyRole::SpecializedMcp).unwrap());
        assert_eq!(db.role_for(&fp(&a)).unwrap(), Some((principal, KeyRole::SpecializedMcp)));
        assert!(!db.set_key_role("SHA256:nobody", KeyRole::User).unwrap(), "an unbound key has no role to set");
        assert_eq!(db.role_for("SHA256:nobody").unwrap(), None);
        // `authenticate` keeps answering with the principal alone.
        assert_eq!(db.authenticate(&fp(&a)).unwrap(), Some(principal));
    }

    #[test]
    fn rebinding_a_key_resets_its_role_to_unknown() {
        let db = AuthDb::temporary().unwrap();
        let key = make_test_key();
        let (first, second) = (PrincipalId::new(), PrincipalId::new());
        db.add_key(first, &key, None).unwrap();
        db.set_key_role(&fp(&key), KeyRole::User).unwrap();
        db.rebind_key(second, &key, None).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((second, KeyRole::Unknown)));
        // Rebinding to the same principal is still a new trust decision.
        db.set_key_role(&fp(&key), KeyRole::User).unwrap();
        db.rebind_key(second, &key, None).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((second, KeyRole::Unknown)));
    }

    #[test]
    fn key_role_spellings_round_trip() {
        for role in [KeyRole::User, KeyRole::SpecializedMcp, KeyRole::Unknown] {
            assert_eq!(KeyRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(KeyRole::parse("specialized-mcp"), Some(KeyRole::SpecializedMcp));
        assert_eq!(KeyRole::parse("admin"), None);
    }

    #[test]
    fn opens_in_wal_mode() {
        let db = AuthDb::temporary().unwrap();
        let mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }
}
