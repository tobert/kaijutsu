//! Keep the advisory high-water mark and the model-visible instruction
//! together. A new context starts with no mark even after rotation.

use super::*;

impl BlockStore {
    pub(crate) fn insert_actor_reminder(
        &self, context: ContextId, band: u8, notice: impl FnOnce(u8) -> String,
    ) -> BlockStoreResult<bool> {
        let Some(handle) = self.journaling_db()? else { return Ok(false) };
        let mut entry = self.get_mut(context).ok_or(BlockStoreError::DocumentNotFound(context))?;
        let db = handle.lock();
        let Some(previous) = db.actor_reminder_band(context).map_err(|e| BlockStoreError::Db(e.to_string()))? else {
            return Ok(false);
        };
        if previous >= band { return Ok(false); }
        self.accept_locked_recorded(context, &mut entry, Some(db), |entry| {
            let after = entry.doc.block_ids_ordered().last().copied();
            Self::prepare_insert(entry, context, None, after.as_ref(), Role::System,
                BlockKind::Notification, notice(previous), Status::Done, ContentType::Plain, PrincipalId::system(), None)
        }, |db, _| db.advance_actor_reminder(context, previous, band))?;
        Ok(true)
    }
}
