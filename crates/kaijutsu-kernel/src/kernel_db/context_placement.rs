//! Context placement: where a context's inference runs.
//!
//! `contexts.placement` is `client` for a context an external client drives
//! (a session placed by `kj session attach` under an rc directory that
//! declares client-driven sessions) and NULL for every other context, whose
//! turns the kernel runs. It is written with the performer and never changes.

use super::*;

/// The stored value for a client-driven context.
pub(super) const CLIENT: &str = "client";

/// Where a context's inference runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextPlacement {
    /// The kernel runs the context's turns.
    Kernel,
    /// An external client drives the context; the kernel runs no turns in it.
    Client,
}

impl ContextPlacement {
    /// `client` or `kernel`, as `kj` prints it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kernel => "kernel",
            Self::Client => "client",
        }
    }
}

/// Refuses a change to `contexts.placement` once the row has a performer or
/// a placement, so the placement is fixed when the context is made.
pub(super) const CONTEXT_PLACEMENT_FIXED: &str = "
    CREATE TRIGGER IF NOT EXISTS contexts_placement_fixed
        BEFORE UPDATE OF placement ON contexts
        WHEN NEW.placement IS NOT OLD.placement
          AND (OLD.placement IS NOT NULL OR OLD.performer IS NOT NULL)
        BEGIN SELECT RAISE(ABORT, 'contexts.placement is fixed when the context is made'); END;";

impl KernelDb {
    /// The placement of `context`. A missing row is `NotFound`; a stored
    /// value other than `client` or NULL is a validation error, never read
    /// as the kernel placement.
    pub fn context_placement(&self, context: ContextId) -> KernelDbResult<ContextPlacement> {
        let stored: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT placement FROM contexts WHERE context_id = ?1",
                params![blob_param(context.as_bytes())],
                |r| r.get(0),
            )
            .optional()?;
        match stored {
            None => Err(KernelDbError::NotFound(format!("context {}", context.short()))),
            Some(None) => Ok(ContextPlacement::Kernel),
            Some(Some(value)) if value == CLIENT => Ok(ContextPlacement::Client),
            Some(Some(value)) => Err(KernelDbError::Validation(format!(
                "context {} has placement '{value}', and the only stored placement is '{CLIENT}'",
                context.short()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::{insert_context_with_doc, make_context_row, seed_characters, setup_test_db};

    fn performed(db: &KernelDb, client: bool) -> (ContextId, PrincipalId) {
        let ws = setup_test_db(db);
        let performer = seed_characters(db, &[&format!("p-{}", ContextId::new().short())])[0];
        let supervisor = make_context_row(None);
        insert_context_with_doc(db, &supervisor, ws);
        let row = make_context_row(None);
        insert_context_with_doc(db, &row, ws);
        if client {
            db.write_context_character_client(row.context_id, performer, Some(supervisor.context_id)).unwrap();
        } else {
            db.write_context_character(row.context_id, performer, Some(supervisor.context_id), None).unwrap();
        }
        (row.context_id, performer)
    }

    /// Falsified by dropping the trigger: either update then lands.
    #[test]
    fn placement_is_fixed_once_the_context_has_a_performer() {
        let db = KernelDb::temporary().unwrap();
        let (client, _) = performed(&db, true);
        let (native, _) = performed(&db, false);
        assert_eq!(db.context_placement(client).unwrap(), ContextPlacement::Client);
        assert_eq!(db.context_placement(native).unwrap(), ContextPlacement::Kernel);
        for (ctx, value) in [(client, None), (native, Some(CLIENT))] {
            let error = db
                .conn
                .execute("UPDATE contexts SET placement = ?2 WHERE context_id = ?1", params![blob_param(ctx.as_bytes()), value])
                .unwrap_err();
            assert!(error.to_string().contains("placement is fixed"), "{error}");
        }
        assert_eq!(db.context_placement(client).unwrap(), ContextPlacement::Client);
        assert_eq!(db.context_placement(native).unwrap(), ContextPlacement::Kernel);
    }

    /// A database from before the column gains it on open: its contexts
    /// read as kernel-placed, and the trigger fixes the placement after.
    ///
    /// Falsified by dropping the ALTER or the trigger from the migration path.
    #[test]
    fn an_existing_database_gains_the_column_and_the_trigger() {
        let db = KernelDb::temporary().unwrap();
        let (old, _) = performed(&db, false);
        db.conn
            .execute_batch("DROP TRIGGER contexts_placement_fixed; ALTER TABLE contexts DROP COLUMN placement;")
            .unwrap();
        assert!(!KernelDb::has_column(&db.conn, "contexts", "placement").unwrap());
        KernelDb::apply_additive_migrations(&db.conn).unwrap();
        assert_eq!(db.context_placement(old).unwrap(), ContextPlacement::Kernel);
        let error = db
            .conn
            .execute("UPDATE contexts SET placement = 'client' WHERE context_id = ?1", params![blob_param(old.as_bytes())])
            .unwrap_err();
        assert!(error.to_string().contains("placement is fixed"), "{error}");
    }

    /// Falsified by a CHECK that admits other values, or a reader that maps
    /// them to the kernel placement.
    #[test]
    fn only_client_is_stored() {
        let db = KernelDb::temporary().unwrap();
        let ws = setup_test_db(&db);
        let row = make_context_row(None);
        insert_context_with_doc(&db, &row, ws);
        let refused = db
            .conn
            .execute("UPDATE contexts SET placement = 'native' WHERE context_id = ?1", params![blob_param(row.context_id.as_bytes())]);
        assert!(refused.is_err(), "a placement other than client is refused by the schema");
        assert!(matches!(db.context_placement(ContextId::new()), Err(KernelDbError::NotFound(_))));
    }
}
