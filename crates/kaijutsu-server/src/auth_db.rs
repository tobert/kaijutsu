//! SQLite-backed SSH public key keyring (`auth.db`).
//!
//! Resolves SSH key fingerprints to `PrincipalId` and stores bare `principals`
//! bookkeeping rows; character names live in `kernel.db` (`docs/character.md`).

use kaijutsu_types::PrincipalId;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OptionalExtension, Result as SqliteResult, params};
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
    /// A person's own key; may drive console assist and open `kaijutsu-console`.
    User,
    /// A key handed to an agent bridge or MCP seat (replaces `specialized_mcp`).
    Agent,
    /// Execution provider. May open only the `kaijutsu-kaishd` subsystem.
    Kaishd,
    /// Enrolled headset or control-surface device key (`kaijutsu-xr` / `kaijutsu-control`).
    Device,
    /// Audio rig daemon key (`kaijutsu-audio`).
    Audio,
    /// Video rig daemon key (`kaijutsu-video`, reserved).
    Video,
    /// Not classified. Every key bound without a role, and every key after a
    /// rebind, is this.
    Unknown,
}

impl KeyRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Kaishd => "kaishd",
            Self::Device => "device",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Unknown => "unknown",
        }
    }

    /// Parses the stored Wave 2 role spelling. Legacy `specialized_mcp` is
    /// migrated in place by [`AuthDb::open`] and rejected here.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(Self::User),
            "agent" => Some(Self::Agent),
            "kaishd" => Some(Self::Kaishd),
            "device" => Some(Self::Device),
            "audio" => Some(Self::Audio),
            "video" => Some(Self::Video),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// A live enrollment of an agent key: the person it works for. It grants the
/// agent only the bootstrap of its own seat under that person's root console,
/// never a role, a root's authority or a receipt authored as the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEnrollment {
    pub fingerprint: String,
    /// The character the key was bound to when enrolled.
    pub agent_principal: PrincipalId,
    /// The root character (person) the agent works for.
    pub owner_principal: PrincipalId,
    pub enrolled_at: i64,
}

/// Why an enrollment was refused. Nothing changes on any of these.
#[derive(Debug, PartialEq, Eq)]
pub enum EnrollRefusal {
    /// No key has this fingerprint.
    NoSuchKey,
    /// A `user` key is a person's own; it has no use for an agent enrollment.
    UserKey,
    KaishdKey,
    /// An `audio` or `video` rig key cannot be enrolled as an agent or device.
    RigKey(KeyRole),
    /// The key is already enrolled, for this owner or another. Revoke first.
    AlreadyEnrolled(PrincipalId),
}

impl std::fmt::Display for EnrollRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchKey => f.write_str("no key has that fingerprint"),
            Self::KaishdKey => f.write_str("a kaishd key can register an execution provider only"),
            Self::UserKey => f.write_str("the key has role user, a person's own key; an agent enrollment is for an agent or device key"),
            Self::RigKey(role) => write!(f, "a {} key cannot be enrolled as an agent or device", role.as_str()),
            Self::AlreadyEnrolled(owner) => write!(f, "the key is already enrolled to {}; revoke it first", owner.short()),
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
    role TEXT NOT NULL DEFAULT 'unknown' CHECK (role IN ('user', 'agent', 'kaishd', 'device', 'audio', 'video', 'unknown'))
);

-- An agent key an operator has deliberately tied to the person it works for.
-- One row per key; revoking deletes the row. Nothing writes it but the host
-- CLI. A key with no row here is not enrolled, which is every key a file had
-- before this table existed. Deleting the key deletes its row, so a key bound
-- again later starts unenrolled; `agent_principal` is the principal the key
-- was bound to and `enrolled_role` the role it held when it was enrolled, so a
-- rebind or a role change (even by an older binary, which does not know this
-- table) leaves the row inert.
CREATE TABLE IF NOT EXISTS agent_enrollments (
    fingerprint TEXT NOT NULL PRIMARY KEY REFERENCES credentials(fingerprint) ON DELETE CASCADE,
    agent_principal BLOB NOT NULL,
    owner_principal BLOB NOT NULL,
    enrolled_at INTEGER NOT NULL DEFAULT (unixepoch()),
    enrolled_role TEXT NOT NULL DEFAULT ''
);
"#;

/// Why [`AuthDb::open`] failed.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// The file is in a shape this build cannot use. Nothing was written.
    #[error("{0}")]
    OldShape(String),
}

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

    /// Refuse a file whose existing tables are in an older shape:
    /// `CREATE TABLE IF NOT EXISTS` would leave them as they are, and keys
    /// would authenticate while adding one failed. Reads only.
    fn refuse_old_shape(conn: &Connection, path: &Path) -> Result<(), OpenError> {
        let column = |table: &str, column: &str| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                [table, column],
                |r| r.get::<_, bool>(0),
            )
        };
        let table_sql = |table: &str| {
            conn.query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| {
                r.get::<_, String>(0)
            })
            .optional()
        };
        let why = if column("principals", "username")? {
            "`principals` still has its `username` column"
        } else if table_sql("credentials")?.is_some_and(|sql| !sql.contains("'kaishd'")) {
            "`credentials` has no `role` column that allows `kaishd`"
        } else if table_sql("agent_enrollments")?.is_some() && !column("agent_enrollments", "enrolled_role")? {
            "`agent_enrollments` has no `enrolled_role` column"
        } else {
            return Ok(());
        };
        Err(OpenError::OldShape(format!(
            "nothing was written: {} is too old for this build because {why}. Convert a copy with the build \
             tagged `last-migrations`; see docs/operating.md, \"A database too old to open\"",
            path.display()
        )))
    }

    /// Migrate a pre-Wave-2 `auth.db` in place: `specialized_mcp` -> `agent`
    /// and expand `credentials.role` CHECK to Wave 2 roles.
    ///
    /// `PRAGMA foreign_keys = OFF` MUST run outside a transaction in SQLite;
    /// otherwise `DROP TABLE credentials` triggers `ON DELETE CASCADE` and
    /// wipes `agent_enrollments`. After commit we re-enable foreign keys and
    /// assert `PRAGMA foreign_key_check` is clean.
    fn migrate_wave2_if_needed(conn: &Connection, path: &Path) -> Result<(), OpenError> {
        let Some(sql) = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'credentials'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(());
        };
        let needs_migration = sql.contains("'specialized_mcp'")
            || !sql.contains("'agent'")
            || !sql.contains("'device'")
            || !sql.contains("'audio'")
            || !sql.contains("'video'");
        if !needs_migration {
            return Ok(());
        }

        // Disable foreign keys OUTSIDE any transaction so DROP TABLE does not
        // cascade-delete `agent_enrollments`.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        let fk_state: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        if fk_state != 0 {
            return Err(OpenError::OldShape(format!(
                "refusing Wave 2 auth.db migration on {}: could not disable foreign_keys outside transaction",
                path.display()
            )));
        }

        let migration_result = (|| -> Result<(), OpenError> {
            let has_enrollments: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'agent_enrollments')",
                [],
                |r| r.get(0),
            )?;
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            let step = (|| -> Result<(), OpenError> {
                conn.execute_batch(
                    "CREATE TABLE credentials_v2 (
                        fingerprint TEXT NOT NULL PRIMARY KEY,
                        principal_id BLOB NOT NULL,
                        kind TEXT NOT NULL DEFAULT 'ssh_key',
                        key_type TEXT NOT NULL,
                        key_blob BLOB NOT NULL,
                        comment TEXT,
                        created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                        last_used_at INTEGER,
                        role TEXT NOT NULL DEFAULT 'unknown' CHECK (role IN ('user', 'agent', 'kaishd', 'device', 'audio', 'video', 'unknown'))
                    );
                    INSERT INTO credentials_v2 (fingerprint, principal_id, kind, key_type, key_blob, comment, created_at, last_used_at, role)
                    SELECT fingerprint, principal_id, kind, key_type, key_blob, comment, created_at, last_used_at,
                           CASE WHEN role = 'specialized_mcp' THEN 'agent' ELSE role END
                    FROM credentials;
                    DROP TABLE credentials;
                    ALTER TABLE credentials_v2 RENAME TO credentials;",
                )?;
                if has_enrollments {
                    conn.execute_batch(
                        "UPDATE agent_enrollments SET enrolled_role = 'agent' WHERE enrolled_role = 'specialized_mcp';",
                    )?;
                }
                // Validate foreign-key integrity BEFORE committing so any
                // orphan row rolls back cleanly instead of persisting.
                let fk_violations: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_foreign_key_check",
                    [],
                    |r| r.get(0),
                )?;
                if fk_violations != 0 {
                    return Err(OpenError::OldShape(format!(
                        "Wave 2 auth.db migration on {} found {fk_violations} foreign key violation(s); rolled back",
                        path.display()
                    )));
                }
                Ok(())
            })();
            if let Err(err) = step {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(err);
            }
            if let Err(err) = conn.execute_batch("COMMIT;") {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(err.into());
            }
            Ok(())
        })();

        // Always restore foreign_keys enforcement regardless of outcome.
        let restore_fk = conn.execute_batch("PRAGMA foreign_keys = ON;");
        migration_result?;
        restore_fk?;
        Ok(())
    }

    /// Open or create an auth database at the given path.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, OpenError> {
        if let Some(parent) = path.as_ref().parent() {
            let _ = fs::create_dir_all(parent);
        }
        let path = path.as_ref();
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Closing the last connection folds the write-ahead log into the
        // file. A refused database keeps both as they are.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        Self::refuse_old_shape(&conn, path)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        Self::migrate_wave2_if_needed(&conn, path)?;
        Self::init_connection(&conn)?;
        conn.execute_batch(SCHEMA)?;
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
    ///
    /// A role change ends the key's enrollment: it was granted to the key as it
    /// was, and a key that is now something else needs a new decision.
    pub fn set_key_role(&self, fingerprint: &str, role: KeyRole) -> SqliteResult<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = self.conn.execute(
            "UPDATE credentials SET role = ?2 WHERE fingerprint = ?1",
            params![fingerprint, role.as_str()],
        )?;
        self.conn.execute(
            "DELETE FROM agent_enrollments WHERE fingerprint = ?1 AND enrolled_role != ?2",
            params![fingerprint, role.as_str()],
        )?;
        tx.commit()?;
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

    // SSH key management

    /// Bind a key to an existing `principal_id`. Errors if the fingerprint is already bound
    /// (use `rebind_key` to move an existing key).
    pub fn add_key(
        &self,
        principal_id: PrincipalId,
        key: &ssh_key::PublicKey,
        comment: Option<&str>,
    ) -> SqliteResult<String> {
        self.add_key_with_role(principal_id, key, comment, KeyRole::Unknown)
    }

    /// Bind a key to an existing `principal_id` with `role` in one
    /// transaction, so a failure leaves neither the key nor a principal row.
    /// Errors, changing nothing, if the fingerprint is already bound.
    pub fn add_key_with_role(
        &self,
        principal_id: PrincipalId,
        key: &ssh_key::PublicKey,
        comment: Option<&str>,
        role: KeyRole,
    ) -> SqliteResult<String> {
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let key_type = key.algorithm().to_string();
        let key_blob = key.to_bytes().map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;

        let tx = self.conn.unchecked_transaction()?;
        self.ensure_principal_row(principal_id)?;
        self.conn.execute(
            "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, comment, role)
             VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5, ?6)",
            params![
                fingerprint,
                principal_id.as_bytes().as_slice(),
                key_type,
                key_blob,
                comment,
                role.as_str()
            ],
        )?;
        tx.commit()?;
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
        self.rebind_key_with_role(principal_id, key, comment, KeyRole::Unknown)
    }

    /// [`rebind_key`](Self::rebind_key) that sets `role` in the same
    /// transaction instead of resetting it to unknown.
    pub fn rebind_key_with_role(
        &self,
        principal_id: PrincipalId,
        key: &ssh_key::PublicKey,
        comment: Option<&str>,
        role: KeyRole,
    ) -> SqliteResult<String> {
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let key_type = key.algorithm().to_string();
        let key_blob = key.to_bytes().map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?;

        let tx = self.conn.unchecked_transaction()?;
        self.ensure_principal_row(principal_id)?;
        self.conn.execute(
            "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, comment, last_used_at, role)
             VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5, NULL, ?6)
             ON CONFLICT(fingerprint) DO UPDATE SET
                 principal_id = excluded.principal_id,
                 key_type = excluded.key_type,
                 key_blob = excluded.key_blob,
                 comment = excluded.comment,
                 last_used_at = NULL,
                 role = excluded.role",
            params![
                fingerprint,
                principal_id.as_bytes().as_slice(),
                key_type,
                key_blob,
                comment,
                role.as_str()
            ],
        )?;
        // A rebind is a new trust decision, so it ends the key's enrollment.
        self.conn.execute("DELETE FROM agent_enrollments WHERE fingerprint = ?1", params![fingerprint])?;
        tx.commit()?;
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

impl AuthDb {
    /// Enroll the agent key `fingerprint` to work for `owner`, bound to the
    /// principal it has now. Host-only: the offline CLI is the only caller.
    /// Refuses, changing nothing, a key that does not exist, a `user` key and
    /// a key already enrolled.
    pub fn enroll_agent_key(&self, fingerprint: &str, owner: PrincipalId) -> Result<AgentEnrollment, EnrollRefusalOrDb> {
        let tx = self.conn.unchecked_transaction()?;
        let Some((agent, role)) = self.role_for(fingerprint)? else {
            return Err(EnrollRefusal::NoSuchKey.into());
        };
        if role == KeyRole::User {
            return Err(EnrollRefusal::UserKey.into());
        }
        if role == KeyRole::Kaishd {
            return Err(EnrollRefusal::KaishdKey.into());
        }
        if matches!(role, KeyRole::Audio | KeyRole::Video) {
            return Err(EnrollRefusal::RigKey(role).into());
        }
        if let Some(existing) = self.agent_enrollment(fingerprint)? {
            return Err(EnrollRefusal::AlreadyEnrolled(existing.owner_principal).into());
        }
        self.conn.execute(
            "INSERT INTO agent_enrollments (fingerprint, agent_principal, owner_principal, enrolled_role) VALUES (?1, ?2, ?3, ?4)",
            params![fingerprint, agent.as_bytes().as_slice(), owner.as_bytes().as_slice(), role.as_str()],
        )?;
        tx.commit()?;
        Ok(self.agent_enrollment(fingerprint)?.expect("the enrollment just written"))
    }

    /// Revoke a key's enrollment. Returns whether it had one. The next call a
    /// session makes under the key finds none.
    pub fn revoke_agent_key(&self, fingerprint: &str) -> SqliteResult<bool> {
        let deleted = self.conn.execute("DELETE FROM agent_enrollments WHERE fingerprint = ?1", params![fingerprint])?;
        Ok(deleted > 0)
    }

    /// The enrollment row stored for `fingerprint`, whether or not it is
    /// still valid ([`Self::enrolled_owner`] is the question a gate asks).
    pub fn agent_enrollment(&self, fingerprint: &str) -> SqliteResult<Option<AgentEnrollment>> {
        let mut stmt = self.conn.prepare(
            "SELECT fingerprint, agent_principal, owner_principal, enrolled_at FROM agent_enrollments WHERE fingerprint = ?1",
        )?;
        let mut rows = stmt.query(params![fingerprint])?;
        match rows.next()? {
            Some(row) => Ok(Some(row_to_enrollment(row)?)),
            None => Ok(None),
        }
    }

    /// The person the key `fingerprint` works for, when it is enrolled, the key
    /// is still bound to `principal` (the character the caller says it is) and
    /// still holds the role it was enrolled with. Read on every call: a
    /// revocation, a removal, a rebind or a role change shows on the next one.
    /// `None` for every other case.
    pub fn enrolled_owner(&self, fingerprint: &str, principal: PrincipalId) -> SqliteResult<Option<PrincipalId>> {
        let mut stmt = self.conn.prepare(
            "SELECT e.owner_principal, e.agent_principal, c.principal_id, e.enrolled_role = c.role AND c.role IN ('unknown', 'agent', 'device')
             FROM agent_enrollments e JOIN credentials c ON c.fingerprint = e.fingerprint
             WHERE e.fingerprint = ?1",
        )?;
        let mut rows = stmt.query(params![fingerprint])?;
        let Some(row) = rows.next()? else { return Ok(None) };
        let owner = principal_at(row, 0)?;
        let enrolled_for = principal_at(row, 1)?;
        let bound_to = principal_at(row, 2)?;
        let same_role: bool = row.get(3)?;
        Ok((same_role && enrolled_for == principal && bound_to == principal).then_some(owner))
    }

    /// Whether some key bound to `agent` is enrolled to work for `owner` right
    /// now, on the same terms as [`Self::enrolled_owner`]. The kernel asks it when
    /// a call does not carry the key, such as an approved create that resumes
    /// after its asker has gone.
    pub fn agent_enrolled_to(&self, agent: PrincipalId, owner: PrincipalId) -> SqliteResult<bool> {
        self.conn.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM agent_enrollments e JOIN credentials c ON c.fingerprint = e.fingerprint
                 WHERE e.agent_principal = ?1 AND e.owner_principal = ?2 AND c.principal_id = ?1
                   AND e.enrolled_role = c.role AND c.role IN ('unknown', 'agent', 'device'))",
            params![agent.as_bytes().as_slice(), owner.as_bytes().as_slice()],
            |row| row.get(0),
        )
    }
}

/// An enrollment refusal, or the database failing.
#[derive(Debug)]
pub enum EnrollRefusalOrDb {
    Refused(EnrollRefusal),
    Db(rusqlite::Error),
}

impl From<EnrollRefusal> for EnrollRefusalOrDb {
    fn from(refusal: EnrollRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<rusqlite::Error> for EnrollRefusalOrDb {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

impl std::fmt::Display for EnrollRefusalOrDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Db(error) => error.fmt(f),
        }
    }
}

fn principal_at(row: &rusqlite::Row<'_>, index: usize) -> SqliteResult<PrincipalId> {
    let bytes: Vec<u8> = row.get(index)?;
    PrincipalId::try_from_slice(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Blob, "invalid PrincipalId bytes".into())
    })
}

fn row_to_enrollment(row: &rusqlite::Row<'_>) -> SqliteResult<AgentEnrollment> {
    Ok(AgentEnrollment {
        fingerprint: row.get(0)?,
        agent_principal: principal_at(row, 1)?,
        owner_principal: principal_at(row, 2)?,
        enrolled_at: row.get(3)?,
    })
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
        let ann = PrincipalId::new();

        db.add_key(hajime, &key, Some("bootstrap")).unwrap();
        db.update_last_used(&fingerprint).unwrap();
        assert!(db.get_key(&fingerprint).unwrap().unwrap().last_used_at.is_some());

        db.rebind_key(ann, &key, Some("ann@ember")).unwrap();

        assert_eq!(db.authenticate(&fingerprint).unwrap(), Some(ann));
        let rebound = db.get_key(&fingerprint).unwrap().unwrap();
        assert_eq!(rebound.comment.as_deref(), Some("ann@ember"));
        assert!(rebound.last_used_at.is_none(), "a fresh binding has no prior use");

        assert_eq!(db.list_all_keys().unwrap().len(), 1);
    }

    fn fp(key: &ssh_key::PublicKey) -> String {
        key.fingerprint(HashAlg::Sha256).to_string()
    }

    /// The schema without the columns later versions added, as SQL.
    fn without(part: &str) -> String {
        assert!(SCHEMA.contains(part), "{part:?} is in the schema");
        SCHEMA.replace(part, "")
    }

    const ROLE_COLUMN: &str = ",\n    role TEXT NOT NULL DEFAULT 'unknown' CHECK (role IN ('user', 'agent', 'kaishd', 'device', 'audio', 'video', 'unknown'))";
    const ENROLLED_ROLE_COLUMN: &str = ",\n    enrolled_role TEXT NOT NULL DEFAULT ''";

    #[test]
    fn an_auth_db_in_an_old_shape_is_refused_and_left_alone() {
        let shapes = [
            ("usernames", SCHEMA.replace("id BLOB NOT NULL PRIMARY KEY,", "id BLOB NOT NULL PRIMARY KEY,\n    username TEXT NOT NULL UNIQUE,")),
            ("no role", without(ROLE_COLUMN)),
            ("a role with no kaishd", without("'kaishd', ")),
            ("no enrolled role", without(ENROLLED_ROLE_COLUMN)),
            // The schema would add the missing table if it ran first.
            ("no role and no enrollments", {
                let (keys_only, _) = SCHEMA.split_once("-- An agent key").expect("the enrollments comment");
                keys_only.replace(ROLE_COLUMN, "")
            }),
        ];
        for (name, sql) in shapes {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("auth.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
            conn.execute_batch(&sql).unwrap();
            drop(conn);
            // The file and, where there is one, its write-ahead log.
            let bytes = || {
                (std::fs::read(&path).unwrap(), std::fs::read(path.with_file_name("auth.db-wal")).unwrap_or_default())
            };
            let before = bytes();
            let error = match AuthDb::open(&path) {
                Ok(_) => panic!("opened an auth.db with {name}"),
                Err(e) => e.to_string(),
            };
            assert!(error.contains("nothing was written") && error.contains("`last-migrations`"), "{name}: {error}");
            assert!(error.contains("docs/operating.md, \"A database too old to open\""), "{name}: {error}");
            assert!(bytes() == before, "{name}: the refused file changed");
        }
    }

    /// Every stored row of the three tables, as text.
    fn rows(path: &std::path::Path) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let mut out = Vec::new();
        for query in [
            "SELECT hex(id) || ' ' || created_at FROM principals ORDER BY 1",
            "SELECT fingerprint || hex(principal_id) || kind || key_type || hex(key_blob) || ifnull(comment, '-')
                    || created_at || ifnull(last_used_at, '-') || role FROM credentials ORDER BY 1",
            "SELECT fingerprint || hex(agent_principal) || hex(owner_principal) || enrolled_at || enrolled_role
             FROM agent_enrollments ORDER BY 1",
        ] {
            let mut stmt = conn.prepare(query).unwrap();
            out.extend(stmt.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap));
        }
        out
    }

    /// A current file opens and authenticates as it did, whether it was
    /// created with its columns or had the role columns added to it.
    #[test]
    fn a_current_auth_db_opens_and_authenticates_as_before() {
        let added = format!(
            "{}{}; {};",
            without(ROLE_COLUMN).replace(ENROLLED_ROLE_COLUMN, ""),
            "ALTER TABLE credentials ADD COLUMN role TEXT NOT NULL DEFAULT 'unknown' \
             CHECK (role IN ('user', 'agent', 'kaishd', 'device', 'audio', 'video', 'unknown'))",
            "ALTER TABLE agent_enrollments ADD COLUMN enrolled_role TEXT NOT NULL DEFAULT ''",
        );
        for schema in [SCHEMA.to_string(), added] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("auth.db");
            Connection::open(&path).unwrap().execute_batch(&schema).unwrap();
            let [user, agent, daemon] = [make_test_key(), make_test_key(), make_test_key()];
            let [amy, model, host] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
            {
                let db = AuthDb::open(&path).unwrap();
                db.add_key_with_role(amy, &user, Some("amy@host"), KeyRole::User).unwrap();
                db.add_key_with_role(model, &agent, None, KeyRole::Agent).unwrap();
                db.add_key_with_role(host, &daemon, None, KeyRole::Kaishd).unwrap();
                db.enroll_agent_key(&fp(&agent), amy).unwrap();
                db.update_last_used(&fp(&user)).unwrap();
            }
            let before = rows(&path);
            let db = AuthDb::open(&path).unwrap();
            for (key, principal, role) in
                [(&user, amy, KeyRole::User), (&agent, model, KeyRole::Agent), (&daemon, host, KeyRole::Kaishd)]
            {
                assert_eq!(db.authenticate_with_role(&fp(key)).unwrap(), Some((principal, role)));
            }
            assert_eq!(db.enrolled_owner(&fp(&agent), model).unwrap(), Some(amy));
            assert!(matches!(
                db.enroll_agent_key(&fp(&daemon), amy),
                Err(EnrollRefusalOrDb::Refused(EnrollRefusal::KaishdKey))
            ));
            drop(db);
            assert_eq!(rows(&path), before);
        }
    }

    #[test]
    fn enrollment_is_per_key_deliberate_and_revocable() {
        let db = AuthDb::temporary().unwrap();
        let (agent, owner) = (PrincipalId::new(), PrincipalId::new());
        let (a, b) = (make_test_key(), make_test_key());
        db.add_key(agent, &a, None).unwrap();
        db.add_key(agent, &b, None).unwrap();
        // Fresh keys are not enrolled, for the owner or for anyone.
        assert_eq!(db.enrolled_owner(&fp(&a), agent).unwrap(), None);
        let enrolled = db.enroll_agent_key(&fp(&a), owner).unwrap();
        assert_eq!((enrolled.owner_principal, enrolled.agent_principal), (owner, agent));
        // The sibling key on the same character is not enrolled by it.
        assert_eq!(db.enrolled_owner(&fp(&a), agent).unwrap(), Some(owner));
        assert_eq!(db.enrolled_owner(&fp(&b), agent).unwrap(), None);
        // Another principal claiming this key is not the enrolled character.
        assert_eq!(db.enrolled_owner(&fp(&a), PrincipalId::new()).unwrap(), None);
        // Enrolling twice refuses, even for the same owner, and changes nothing.
        for again in [owner, PrincipalId::new()] {
            assert!(matches!(db.enroll_agent_key(&fp(&a), again), Err(EnrollRefusalOrDb::Refused(EnrollRefusal::AlreadyEnrolled(o))) if o == owner));
        }
        assert_eq!(db.enrolled_owner(&fp(&a), agent).unwrap(), Some(owner));
        // Revocation is immediate and leaves the sibling alone.
        db.enroll_agent_key(&fp(&b), owner).unwrap();
        assert!(db.revoke_agent_key(&fp(&a)).unwrap());
        assert!(!db.revoke_agent_key(&fp(&a)).unwrap(), "nothing left to revoke");
        assert_eq!(db.enrolled_owner(&fp(&a), agent).unwrap(), None);
        assert_eq!(db.enrolled_owner(&fp(&b), agent).unwrap(), Some(owner), "rotation: the new key stands");
    }

    #[test]
    fn enrolling_refuses_a_missing_key_and_a_user_key() {
        let db = AuthDb::temporary().unwrap();
        let (person, owner) = (PrincipalId::new(), PrincipalId::new());
        let key = make_test_key();
        db.add_key_with_role(person, &key, None, KeyRole::User).unwrap();
        assert!(matches!(db.enroll_agent_key(&fp(&key), owner), Err(EnrollRefusalOrDb::Refused(EnrollRefusal::UserKey))));
        assert!(matches!(db.enroll_agent_key("SHA256:nobody", owner), Err(EnrollRefusalOrDb::Refused(EnrollRefusal::NoSuchKey))));
        assert_eq!(db.agent_enrollment(&fp(&key)).unwrap(), None);
    }

    /// Removing a key, rebinding it, or an older binary rebinding it leaves no
    /// enrollment that a later binding could inherit.
    #[test]
    fn a_removed_or_rebound_key_loses_its_enrollment() {
        let db = AuthDb::temporary().unwrap();
        let (agent, owner, other) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let key = make_test_key();
        db.add_key(agent, &key, None).unwrap();
        db.enroll_agent_key(&fp(&key), owner).unwrap();
        // Rebind through this binary: the row goes with the old binding.
        db.rebind_key(other, &key, None).unwrap();
        assert_eq!(db.agent_enrollment(&fp(&key)).unwrap(), None);
        assert_eq!(db.enrolled_owner(&fp(&key), other).unwrap(), None);
        // Rebind the way an older binary does, which knows no enrollment table.
        db.rebind_key(agent, &key, None).unwrap();
        db.enroll_agent_key(&fp(&key), owner).unwrap();
        db.conn.execute(
            "UPDATE credentials SET principal_id = ?2 WHERE fingerprint = ?1", params![fp(&key), other.as_bytes().as_slice()],
        ).unwrap();
        assert_eq!(db.enrolled_owner(&fp(&key), other).unwrap(), None, "enrolled for another character");
        assert_eq!(db.enrolled_owner(&fp(&key), agent).unwrap(), None, "no longer bound to that character");
        // Removal takes the row; binding the same key again starts unenrolled.
        db.conn.execute("UPDATE credentials SET principal_id = ?2 WHERE fingerprint = ?1", params![fp(&key), agent.as_bytes().as_slice()]).unwrap();
        assert_eq!(db.enrolled_owner(&fp(&key), agent).unwrap(), Some(owner));
        assert!(db.remove_key(&fp(&key)).unwrap());
        assert_eq!(db.agent_enrollment(&fp(&key)).unwrap(), None, "the cascade removes the row");
        db.add_key(agent, &key, None).unwrap();
        assert_eq!(db.enrolled_owner(&fp(&key), agent).unwrap(), None);
    }

    /// An enrollment is for the key as it was: any role change ends it, a user
    /// promotion included, and a change an older binary makes (which does not know
    /// the table) leaves the row inert rather than live.
    #[test]
    fn a_role_change_ends_the_enrollment() {
        let db = AuthDb::temporary().unwrap();
        let (agent, owner) = (PrincipalId::new(), PrincipalId::new());
        let key = make_test_key();
        db.add_key(agent, &key, None).unwrap();
        let live = |db: &AuthDb| (db.enrolled_owner(&fp(&key), agent).unwrap(), db.agent_enrolled_to(agent, owner).unwrap());
        db.enroll_agent_key(&fp(&key), owner).unwrap();
        assert_eq!(live(&db), (Some(owner), true));
        // The same role again changes nothing.
        db.set_key_role(&fp(&key), KeyRole::Unknown).unwrap();
        assert_eq!(live(&db), (Some(owner), true));
        for role in [KeyRole::Agent, KeyRole::Device, KeyRole::User, KeyRole::Unknown] {
            db.set_key_role(&fp(&key), role).unwrap();
            assert_eq!(live(&db), (None, false), "a change to {role:?} left the enrollment live");
            assert_eq!(db.agent_enrollment(&fp(&key)).unwrap(), None, "the row stays after a change to {role:?}");
            // A `user` key cannot be enrolled; the others can, afresh.
            if role != KeyRole::User {
                db.enroll_agent_key(&fp(&key), owner).unwrap();
                assert_eq!(live(&db), (Some(owner), true), "re-enrolling after {role:?}");
            }
        }
        // An older binary changes the role without knowing the enrollment row.
        for role in ["user", "agent"] {
            db.conn.execute("UPDATE credentials SET role = ?2 WHERE fingerprint = ?1", params![fp(&key), role]).unwrap();
            assert_eq!(live(&db), (None, false), "an older binary's change to {role} left the row live");
        }
        // Back to the enrolled role by the same hand, the row is live again: it
        // names the role the key held when it was enrolled.
        db.conn.execute("UPDATE credentials SET role = 'unknown' WHERE fingerprint = ?1", params![fp(&key)]).unwrap();
        assert_eq!(live(&db), (Some(owner), true));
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
        assert!(db.set_key_role(&fp(&a), KeyRole::Agent).unwrap());
        assert_eq!(db.role_for(&fp(&a)).unwrap(), Some((principal, KeyRole::Agent)));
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

    /// Every field of every credential row, for byte-level before/after checks.
    fn snapshot(db: &AuthDb) -> Vec<(String, Vec<u8>, String, Vec<u8>, Option<String>, Option<i64>, String)> {
        let mut stmt = db
            .conn
            .prepare(
                "SELECT fingerprint, principal_id, key_type, key_blob, comment, last_used_at, role
                 FROM credentials ORDER BY fingerprint",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    fn principal_count(db: &AuthDb) -> i64 {
        db.conn.query_row("SELECT COUNT(*) FROM principals", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn add_key_with_role_binds_key_and_role_together() {
        let db = AuthDb::temporary().unwrap();
        let (key, principal) = (make_test_key(), PrincipalId::new());
        db.add_key_with_role(principal, &key, Some("laptop"), KeyRole::User).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((principal, KeyRole::User)));
    }

    /// A key that is already bound is an error and changes nothing: not its
    /// principal, role, comment, blob or `last_used_at`, and no new principal row.
    #[test]
    fn add_key_with_role_on_a_bound_fingerprint_errors_and_leaves_rows_identical() {
        let db = AuthDb::temporary().unwrap();
        let (key, first, second) = (make_test_key(), PrincipalId::new(), PrincipalId::new());
        db.add_key(first, &key, Some("original")).unwrap();
        db.update_last_used(&fp(&key)).unwrap();
        let (rows, principals) = (snapshot(&db), principal_count(&db));

        assert!(db.add_key_with_role(second, &key, Some("other"), KeyRole::User).is_err());
        assert_eq!(snapshot(&db), rows);
        assert_eq!(principal_count(&db), principals, "the failed bind left a principal row");
    }

    /// The principal row and the credential are one transaction: when the
    /// credential insert aborts, the principal row does not survive.
    /// Falsified by dropping the transaction in `add_key_with_role`.
    #[test]
    fn add_key_with_role_is_all_or_nothing() {
        let db = AuthDb::temporary().unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER refuse_credential BEFORE INSERT ON credentials
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let before = principal_count(&db);
        let err = db.add_key_with_role(PrincipalId::new(), &make_test_key(), None, KeyRole::User);
        assert!(err.is_err());
        assert_eq!(principal_count(&db), before, "a half-written bind left a principal row");
        assert!(snapshot(&db).is_empty());
    }

    /// Same, for the rebind path. Falsified by dropping its transaction.
    #[test]
    fn rebind_key_with_role_is_all_or_nothing() {
        let db = AuthDb::temporary().unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER refuse_credential BEFORE INSERT ON credentials
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let before = principal_count(&db);
        assert!(db.rebind_key_with_role(PrincipalId::new(), &make_test_key(), None, KeyRole::User).is_err());
        assert_eq!(principal_count(&db), before);
    }

    #[test]
    fn rebind_key_with_role_moves_the_key_and_sets_the_role_in_one_step() {
        let db = AuthDb::temporary().unwrap();
        let (key, first, second) = (make_test_key(), PrincipalId::new(), PrincipalId::new());
        db.add_key_with_role(first, &key, None, KeyRole::User).unwrap();
        db.rebind_key_with_role(second, &key, None, KeyRole::Agent).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((second, KeyRole::Agent)));
        // Without a role the rebind resets it, as `rebind_key` always has.
        db.rebind_key(first, &key, None).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((first, KeyRole::Unknown)));
    }

    /// Plain `add_key` is insert-only: it never replaces a row, never moves a
    /// key to another principal, never changes a role, and a new key is unknown.
    #[test]
    fn plain_add_key_is_insert_only_and_always_unknown() {
        let db = AuthDb::temporary().unwrap();
        let (key, first, second) = (make_test_key(), PrincipalId::new(), PrincipalId::new());
        db.add_key(first, &key, Some("original")).unwrap();
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((first, KeyRole::Unknown)));
        db.set_key_role(&fp(&key), KeyRole::User).unwrap();
        db.update_last_used(&fp(&key)).unwrap();
        let (rows, principals) = (snapshot(&db), principal_count(&db));

        assert!(db.add_key(second, &key, Some("hijack")).is_err());
        assert!(db.add_key(first, &key, None).is_err());
        assert_eq!(snapshot(&db), rows, "a refused add_key changed a row");
        assert_eq!(principal_count(&db), principals);
        assert_eq!(db.role_for(&fp(&key)).unwrap(), Some((first, KeyRole::User)));
    }

    /// Nothing promotes to `user` implicitly: a plain bind and a rebind both
    /// land on unknown, even when the key held `user` before.
    #[test]
    fn no_implicit_path_yields_the_user_role() {
        let db = AuthDb::temporary().unwrap();
        let (a, b, principal) = (make_test_key(), make_test_key(), PrincipalId::new());
        db.add_key(principal, &a, None).unwrap();
        assert_eq!(db.role_for(&fp(&a)).unwrap().unwrap().1, KeyRole::Unknown);
        db.add_key_with_role(principal, &b, None, KeyRole::User).unwrap();
        db.rebind_key(PrincipalId::new(), &b, None).unwrap();
        assert_eq!(db.role_for(&fp(&b)).unwrap().unwrap().1, KeyRole::Unknown);
    }

    #[test]
    fn key_role_spellings_round_trip() {
        for role in [KeyRole::Agent, KeyRole::Device, KeyRole::Audio, KeyRole::Video, KeyRole::User, KeyRole::Kaishd, KeyRole::Unknown] {
            assert_eq!(KeyRole::parse(role.as_str()), Some(role));
        }
        assert_eq!(KeyRole::parse("specialized_mcp"), None);
        assert_eq!(KeyRole::parse("specialized-mcp"), None);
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

    /// Gate 1 (Wave 2): a pre-Wave-2 SQLite `auth.db` must migrate in place so
    /// `specialized_mcp` becomes `agent`, new roles (`device`, `audio`, `video`)
    /// are allowed by `credentials`'s CHECK constraint, and existing
    /// `agent_enrollments` rows survive intact instead of being wiped by
    /// `ON DELETE CASCADE` during the table rebuild.
    #[test]
    fn pre_wave2_auth_db_migrates_specialized_mcp_to_agent_without_wiping_enrollments() {
        let pre_wave2_schema = r#"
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
    last_used_at INTEGER,
    role TEXT NOT NULL DEFAULT 'unknown' CHECK (role IN ('user', 'specialized_mcp', 'kaishd', 'unknown'))
);
CREATE TABLE agent_enrollments (
    fingerprint TEXT NOT NULL PRIMARY KEY REFERENCES credentials(fingerprint) ON DELETE CASCADE,
    agent_principal BLOB NOT NULL,
    owner_principal BLOB NOT NULL,
    enrolled_at INTEGER NOT NULL DEFAULT (unixepoch()),
    enrolled_role TEXT NOT NULL DEFAULT ''
);
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.db");
        let [owner, mcp_agent, plain_agent, host] =
            [PrincipalId::new(), PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        let [user_key, mcp_key, unknown_key, kaishd_key] =
            [make_test_key(), make_test_key(), make_test_key(), make_test_key()];
        let [user_fp, mcp_fp, unknown_fp, kaishd_fp] =
            [fp(&user_key), fp(&mcp_key), fp(&unknown_key), fp(&kaishd_key)];

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;").unwrap();
            conn.execute_batch(pre_wave2_schema).unwrap();
            for p in [owner, mcp_agent, plain_agent, host] {
                conn.execute("INSERT INTO principals (id) VALUES (?1)", params![p.as_bytes().as_slice()]).unwrap();
            }
            for (f, p, k, r) in [
                (&user_fp, owner, &user_key, "user"),
                (&mcp_fp, mcp_agent, &mcp_key, "specialized_mcp"),
                (&unknown_fp, plain_agent, &unknown_key, "unknown"),
                (&kaishd_fp, host, &kaishd_key, "kaishd"),
            ] {
                conn.execute(
                    "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, role)
                     VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5)",
                    params![f, p.as_bytes().as_slice(), k.algorithm().to_string(), k.to_bytes().unwrap(), r],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO agent_enrollments (fingerprint, agent_principal, owner_principal, enrolled_role)
                 VALUES (?1, ?2, ?3, 'specialized_mcp')",
                params![&mcp_fp, mcp_agent.as_bytes().as_slice(), owner.as_bytes().as_slice()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_enrollments (fingerprint, agent_principal, owner_principal, enrolled_role)
                 VALUES (?1, ?2, ?3, 'unknown')",
                params![&unknown_fp, plain_agent.as_bytes().as_slice(), owner.as_bytes().as_slice()],
            )
            .unwrap();
        }

        let db = AuthDb::open(&path).expect("pre-Wave-2 auth.db must migrate in place");

        let migrated_role: String = db
            .conn
            .query_row("SELECT role FROM credentials WHERE fingerprint = ?1", params![&mcp_fp], |r| r.get(0))
            .unwrap();
        assert_eq!(migrated_role, "agent", "specialized_mcp must migrate to agent");

        let enrollment_count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM agent_enrollments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(enrollment_count, 2, "agent_enrollments must survive table rebuild without ON DELETE CASCADE wipe");

        let mcp_enrolled_role: String = db
            .conn
            .query_row("SELECT enrolled_role FROM agent_enrollments WHERE fingerprint = ?1", params![&mcp_fp], |r| r.get(0))
            .unwrap();
        assert_eq!(mcp_enrolled_role, "agent", "enrolled_role must follow specialized_mcp -> agent");

        let unknown_enrolled_role: String = db
            .conn
            .query_row("SELECT enrolled_role FROM agent_enrollments WHERE fingerprint = ?1", params![&unknown_fp], |r| r.get(0))
            .unwrap();
        assert_eq!(unknown_enrolled_role, "unknown");

        // CHECK constraint must allow the new Wave 2 roles and reject legacy specialized_mcp.
        for new_role in ["agent", "device", "audio", "video"] {
            let probe_key = make_test_key();
            db.conn
                .execute(
                    "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, role)
                     VALUES (?1, ?2, 'ssh_key', ?3, ?4, ?5)",
                    params![fp(&probe_key), host.as_bytes().as_slice(), probe_key.algorithm().to_string(), probe_key.to_bytes().unwrap(), new_role],
                )
                .unwrap_or_else(|e| panic!("CHECK constraint rejected Wave 2 role '{new_role}': {e}"));
        }
        let legacy_key = make_test_key();
        assert!(
            db.conn
                .execute(
                    "INSERT INTO credentials (fingerprint, principal_id, kind, key_type, key_blob, role)
                     VALUES (?1, ?2, 'ssh_key', ?3, ?4, 'specialized_mcp')",
                    params![fp(&legacy_key), host.as_bytes().as_slice(), legacy_key.algorithm().to_string(), legacy_key.to_bytes().unwrap()],
                )
                .is_err(),
            "legacy 'specialized_mcp' must be rejected after Wave 2 migration"
        );

        let fk_violations: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk_violations, 0, "PRAGMA foreign_key_check must be clean after migration");

        // FK cascade must still work after the rebuild.
        assert!(db.remove_key(&mcp_fp).unwrap());
        let remaining: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM agent_enrollments WHERE fingerprint = ?1", params![&mcp_fp], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0, "deleting a credential must still cascade to agent_enrollments");
    }
}
