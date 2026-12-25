use super::*;

pub(crate) const REMINDER_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_context_reminders (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_memberships(context_id),
    band INTEGER NOT NULL CHECK (band IN (25, 50, 75, 90))
);
";

impl KernelDb {
    pub(crate) fn actor_reminder_band(&self, context: ContextId) -> KernelDbResult<Option<u8>> {
        if self.actor_instance(context)?.is_none() { return Ok(None); }
        let band = self.conn.query_row(
            "SELECT band FROM actor_context_reminders WHERE context_id = ?1",
            [blob_param(context.as_bytes())], |row| row.get(0),
        ).optional()?.unwrap_or(0);
        Ok(Some(band))
    }

    pub(crate) fn advance_actor_reminder(&self, context: ContextId, previous: u8, band: u8) -> KernelDbResult<()> {
        if self.conn.is_autocommit() || previous >= band || self.actor_reminder_band(context)? != Some(previous) {
            return Err(KernelDbError::Validation("the context changed during the reminder".into()));
        }
        self.conn.execute(
            "INSERT INTO actor_context_reminders(context_id, band) VALUES (?1, ?2)
             ON CONFLICT(context_id) DO UPDATE SET band = excluded.band",
            params![blob_param(context.as_bytes()), band],
        )?;
        Ok(())
    }
}
