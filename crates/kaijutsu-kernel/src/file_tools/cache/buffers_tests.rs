//! `buffers.db` beside the file documents: every path that makes a buffer
//! dirty records its text, every path that clears the marker deletes the row,
//! and a cold-cache recovery compares the row with the document.

use super::*;
use crate::block_store::shared_block_store;
use crate::buffers_db::{BufferRow, ROW_TEXT_LIMIT};
use crate::vfs::backends::MemoryBackend;
use std::path::Path;

fn tmp_db() -> Arc<Mutex<KernelDb>> {
    Arc::new(Mutex::new(KernelDb::temporary().unwrap()))
}

fn p(s: &str) -> &Path {
    Path::new(s)
}

async fn setup() -> (Arc<MountTable>, SharedBlockStore, Arc<Mutex<KernelDb>>, FileDocumentCache) {
    let blocks = shared_block_store(PrincipalId::system());
    let vfs = Arc::new(MountTable::new());
    vfs.mount("/work", MemoryBackend::new()).await;
    let db = tmp_db();
    let cache = FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone());
    (vfs, blocks, db, cache)
}

fn row(cache: &FileDocumentCache, path: &str) -> Option<BufferRow> {
    cache.buffers_for_test().lock().get(path).unwrap()
}

fn marker(cache: &FileDocumentCache, path: &str) -> bool {
    cache.db.lock().get_dirty_file_buffer(path).unwrap().is_some()
}

/// Load `path` from disk text `disk`, then make it dirty with `text`.
async fn dirty(vfs: &MountTable, cache: &FileDocumentCache, path: &str, disk: &str, text: &str) {
    if !vfs.exists(p(path)).await {
        vfs.write_all(p(path), disk.as_bytes()).await.unwrap();
    }
    cache.try_read_content(path).await.unwrap();
    cache.create_or_replace(path, text, PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
}

fn row_text(cache: &FileDocumentCache, path: &str) -> Option<String> {
    row(cache, path).and_then(|r| r.text)
}

fn changes(cache: &FileDocumentCache) -> u64 {
    cache.buffers_for_test().lock().total_changes_for_test()
}

/// Make the next statement of `kind` on `table` of `buffers.db` fail.
fn fail_buffers(cache: &FileDocumentCache, kind: &str, table: &str) {
    cache
        .buffers_for_test()
        .lock()
        .conn_for_test()
        .execute_batch(&format!(
            "CREATE TRIGGER fault BEFORE {kind} ON {table} BEGIN SELECT RAISE(ABORT, 'buffer fault'); END;"
        ))
        .unwrap();
}

/// Make the next statement of `kind` on `dirty_file_buffers` of `kernel.db` fail.
fn fail_marker(cache: &FileDocumentCache, kind: &str) {
    cache
        .db
        .lock()
        .conn_for_test_mut()
        .execute_batch(&format!(
            "CREATE TRIGGER marker_fault BEFORE {kind} ON dirty_file_buffers BEGIN SELECT RAISE(ABORT, 'marker fault'); END;"
        ))
        .unwrap();
}

/// A restart: a new cache over the same documents and databases.
fn restart(
    cache: FileDocumentCache,
    blocks: &SharedBlockStore,
    vfs: &Arc<MountTable>,
    db: &Arc<Mutex<KernelDb>>,
) -> FileDocumentCache {
    drop(cache);
    FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone())
}

#[tokio::test]
async fn an_edit_records_its_text_and_a_second_edit_replaces_it() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/a.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    assert_eq!(row_text(&cache, path).as_deref(), Some("first"));

    cache.create_or_replace(path, "second 改善 ✓", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    let r = row(&cache, path).unwrap();
    assert_eq!(r.text.as_deref(), Some("second 改善 ✓"));
    assert_eq!(r.text_len, "second 改善 ✓".len() as u64);
    assert_eq!(r.base_hash.as_deref(), Some(crate::buffers_db::text_hash("disk").as_str()));
    assert_eq!(cache.try_read_content(path).await.unwrap(), r.text.unwrap());
    assert!(marker(&cache, path));
}

#[tokio::test]
async fn a_replace_and_its_mark_dirty_write_the_row_once() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/b.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    let before = changes(&cache);
    cache.create_or_replace(path, "replaced", PrincipalId::system()).await.unwrap();
    assert_eq!(changes(&cache), before, "the replace itself writes no row");
    assert_eq!(row_text(&cache, path).as_deref(), Some("first"));
    cache.mark_dirty(path).unwrap();
    assert_eq!(changes(&cache), before + 1);
    assert_eq!(row_text(&cache, path).as_deref(), Some("replaced"));
}

#[tokio::test]
async fn a_mark_dirty_that_changed_nothing_writes_nothing() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/same.md";
    dirty(&vfs, &cache, path, "disk", "text").await;
    let before = changes(&cache);
    cache.mark_dirty(path).unwrap();
    cache.mark_dirty(path).unwrap();
    assert_eq!(changes(&cache), before);
    assert!(marker(&cache, path));
}

#[tokio::test]
async fn a_read_creates_no_document_and_no_row() {
    let (vfs, _blocks, db, cache) = setup().await;
    vfs.write_all(p("/work/r.md"), b"just read").await.unwrap();
    let before = db.lock().list_documents().unwrap().len();
    assert_eq!(cache.read_text("/work/r.md").await.unwrap(), "just read");
    assert_eq!(db.lock().list_documents().unwrap().len(), before);
    assert!(cache.buffers_for_test().lock().list_paths().unwrap().is_empty());
}

#[tokio::test]
async fn a_load_without_an_edit_leaves_no_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    vfs.write_all(p("/work/l.md"), b"loaded").await.unwrap();
    cache.try_read_content("/work/l.md").await.unwrap();
    assert!(row(&cache, "/work/l.md").is_none());
}

#[tokio::test]
async fn a_flush_deletes_the_row_with_the_marker() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/f.md";
    dirty(&vfs, &cache, path, "disk", "edited").await;
    assert!(row(&cache, path).is_some() && marker(&cache, path));
    cache.flush_one(path).await.unwrap();
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
}

#[tokio::test]
async fn a_newer_edit_during_a_flush_keeps_its_marker_and_row_and_deletes_nothing() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/n.md";
    dirty(&vfs, &cache, path, "disk", "one").await;
    let marks = cache.cache.read().get(&file_context_id(path)).unwrap().marks;
    cache.create_or_replace(path, "two", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    // Any delete in the window would lose the newer edit.
    fail_buffers(&cache, "DELETE", "file_buffers");
    fail_marker(&cache, "DELETE");
    cache.settle_clean(path, marks, None).expect("nothing is deleted, so nothing can fail");
    assert_eq!(row_text(&cache, path).as_deref(), Some("two"));
    assert!(marker(&cache, path));
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "two");
    assert!(cold.swap_recovered(path));
}

#[tokio::test]
async fn settling_a_buffer_that_matches_disk_deletes_the_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/s.md";
    dirty(&vfs, &cache, path, "disk", "edited").await;
    cache.create_or_replace(path, "disk", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    assert!(cache.settle_if_disk_matches(path).await.unwrap());
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
}

#[tokio::test]
async fn discarding_a_recovered_swap_deletes_the_row() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/d.md";
    dirty(&vfs, &cache, path, "disk", "unsaved").await;
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "unsaved");
    cold.discard_swap(path).unwrap();
    assert!(row(&cold, path).is_none());
    assert!(!marker(&cold, path));
}

#[tokio::test]
async fn a_discard_whose_row_delete_fails_succeeds_and_the_next_start_deletes_the_orphan() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/d2.md";
    dirty(&vfs, &cache, path, "disk", "unsaved").await;
    let cold = restart(cache, &blocks, &vfs, &db);
    cold.try_read_content(path).await.unwrap();
    fail_buffers(&cold, "DELETE", "file_buffers");
    cold.discard_swap(path).unwrap();
    assert!(!marker(&cold, path));
    assert!(row(&cold, path).is_some(), "the orphan row is still there");
    cold.buffers_for_test().lock().conn_for_test().execute_batch("DROP TRIGGER fault;").unwrap();
    let next = restart(cold, &blocks, &vfs, &db);
    assert!(next.buffers_for_test().lock().list_paths().unwrap().is_empty());
}

#[tokio::test]
async fn a_discard_whose_marker_delete_fails_leaves_marker_and_row_together() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/d3.md";
    dirty(&vfs, &cache, path, "disk", "unsaved").await;
    let cold = restart(cache, &blocks, &vfs, &db);
    cold.try_read_content(path).await.unwrap();
    fail_marker(&cold, "DELETE");
    let err = cold.discard_swap(path).expect_err("must fail loudly");
    assert!(err.contains("marker fault"), "{err}");
    assert!(marker(&cold, path));
    assert!(row(&cold, path).is_some());
    // The document was dropped before the marker was cleared, so a restart
    // reads the disk text and the marker is left stale: an existing window
    // of `discard_swap`, not made worse by the row.
    let next = restart(cold, &blocks, &vfs, &db);
    assert_eq!(next.try_read_content(path).await.unwrap(), "disk");
}

#[tokio::test]
async fn rolling_back_a_write_to_a_clean_buffer_deletes_the_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/rb.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    cache.try_read_content(path).await.unwrap();
    let before = cache.mark_buffer(path).unwrap();
    cache.create_or_replace(path, "bad write", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    assert_eq!(row_text(&cache, path).as_deref(), Some("bad write"));
    cache.roll_back_failed_write(path, before, "bad write", PrincipalId::system()).unwrap();
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
}

#[tokio::test]
async fn a_rollback_whose_marker_delete_fails_errors_and_keeps_marker_and_row() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/rb2.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    // Not cached before the write, so the rollback drops the document.
    let before = cache.mark_buffer(path).unwrap();
    assert!(before.is_none());
    cache.try_read_content(path).await.unwrap();
    cache.create_or_replace(path, "bad write", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    fail_marker(&cache, "DELETE");
    let err = cache
        .roll_back_failed_write(path, None, "bad write", PrincipalId::system())
        .expect_err("must fail loudly");
    assert!(err.contains("marker fault"), "{err}");
    assert!(marker(&cache, path) && row(&cache, path).is_some());
    let _ = restart(cache, &blocks, &vfs, &db);
}

#[tokio::test]
async fn rolling_back_a_write_to_a_dirty_buffer_restores_the_older_text_in_the_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/rd.md";
    dirty(&vfs, &cache, path, "disk", "unsaved").await;
    let before = cache.mark_buffer(path).unwrap();
    cache.create_or_replace(path, "bad write", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    cache.roll_back_failed_write(path, before, "bad write", PrincipalId::system()).unwrap();
    assert_eq!(row_text(&cache, path).as_deref(), Some("unsaved"));
    assert_eq!(cache.try_read_content(path).await.unwrap(), "unsaved");
}

/// An editor's edit is on the block before its mark. A write that fails in
/// between restores that text, and a restart must still find it.
#[tokio::test]
async fn rolling_back_over_an_edit_not_yet_marked_keeps_it_recoverable() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/unmarked.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    // The edit as an editor makes it: on the block, past the cache.
    let (ctx, block) = cache.try_get_or_load(path).await.unwrap();
    blocks.edit_text_as(ctx, &block, 0, "typed", 4, Some(PrincipalId::system())).unwrap();
    let before = cache.mark_buffer(path).unwrap();
    cache.create_or_replace(path, "bad write", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    cache.roll_back_failed_write(path, before, "bad write", PrincipalId::system()).unwrap();
    assert!(marker(&cache, path));
    assert_eq!(row_text(&cache, path).as_deref(), Some("typed"));
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "typed");
}

/// A flush whose marker clear fails has already written the file. Rolling
/// the buffer back then leaves text disk does not hold.
#[tokio::test]
async fn rolling_back_after_the_write_reached_disk_leaves_the_buffer_unsaved() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/landed.md";
    vfs.write_all(p(path), b"old").await.unwrap();
    cache.try_read_content(path).await.unwrap();
    let before = cache.mark_buffer(path).unwrap();
    cache.create_or_replace(path, "new", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    fail_marker(&cache, "DELETE");
    cache.flush_one(path).await.expect_err("the marker clear must fail");
    cache.db.lock().conn_for_test_mut().execute_batch("DROP TRIGGER marker_fault;").unwrap();
    assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"new");

    cache.roll_back_failed_write(path, before, "new", PrincipalId::system()).unwrap();
    assert!(marker(&cache, path));
    assert_eq!(row_text(&cache, path).as_deref(), Some("old"));
    assert_eq!(cache.try_read_content(path).await.unwrap(), "old");
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "old");
    assert!(cold.swap_recovered(path));
}

/// A recovered buffer that settles as equal to disk is no swap any more: with
/// its marker gone there is nothing to acknowledge, and writes go through.
#[tokio::test]
async fn a_recovered_buffer_that_settles_is_no_longer_a_swap() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/settled.md";
    dirty(&vfs, &cache, path, "disk", "disk").await;
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "disk");
    assert!(cold.swap_recovered(path), "precondition: recovered from its marker");

    assert!(cold.settle_if_disk_matches(path).await.unwrap());
    assert!(!marker(&cold, path));
    cold.create_or_replace(path, "next", PrincipalId::system()).await.unwrap();
    cold.mark_dirty(path).unwrap();
    cold.flush_one(path).await.unwrap();
    assert_eq!(vfs.read_all(p(path)).await.unwrap(), b"next");
}

#[tokio::test]
async fn a_cold_recovery_with_a_matching_row_records_no_divergence() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/c.md";
    dirty(&vfs, &cache, path, "disk", "unsaved 改善").await;
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "unsaved 改善");
    assert!(cold.swap_recovered(path));
    assert_eq!(cold.buffer_divergences(10).unwrap().count, 0);
    assert_eq!(row_text(&cold, path).as_deref(), Some("unsaved 改善"));
}

#[tokio::test]
async fn a_tampered_row_is_a_divergence_and_is_rewritten_from_the_document() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/t.md";
    dirty(&vfs, &cache, path, "disk", "the real edit").await;
    cache
        .buffers_for_test()
        .lock()
        .conn_for_test()
        .execute("UPDATE file_buffers SET text = 'tampered' WHERE path = ?1", [path])
        .unwrap();
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "the real edit");
    let report = cold.buffer_divergences(10).unwrap();
    assert_eq!(report.count, 1);
    let d = &report.recent[0];
    assert_eq!(d.path, path);
    assert_eq!(d.kind, "text_differs");
    assert_eq!(d.seen_count, 1);
    assert_eq!(d.document_len, "the real edit".len() as u64);
    assert_eq!(d.document_hash, crate::buffers_db::text_hash("the real edit"));
    assert_eq!(row_text(&cold, path).as_deref(), Some("the real edit"));
}

#[tokio::test]
async fn a_missing_row_is_a_divergence_and_is_recreated_from_the_document() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/m.md";
    dirty(&vfs, &cache, path, "disk", "only in the document").await;
    cache.buffers_for_test().lock().delete(path).unwrap();
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "only in the document");
    assert!(cold.swap_recovered(path));
    let report = cold.buffer_divergences(10).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!(report.recent[0].kind, "row_missing");
    assert_eq!(report.recent[0].buffer_len, None);
    assert_eq!(row_text(&cold, path).as_deref(), Some("only in the document"));
}

#[tokio::test]
async fn recovery_serves_the_document_when_the_row_cannot_be_repaired() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/rr.md";
    dirty(&vfs, &cache, path, "disk", "kept").await;
    cache.buffers_for_test().lock().delete(path).unwrap();
    let cold = restart(cache, &blocks, &vfs, &db);
    fail_buffers(&cold, "INSERT", "file_buffer_divergences");
    assert_eq!(cold.try_read_content(path).await.unwrap(), "kept");
    assert!(cold.swap_recovered(path));
}

#[tokio::test]
async fn two_concurrent_cold_recoveries_of_one_path_record_one_divergence_row() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/cc.md";
    dirty(&vfs, &cache, path, "disk", "unsaved").await;
    cache.buffers_for_test().lock().delete(path).unwrap();
    drop(cache);
    let a = FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone());
    let b = FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone());
    let (ra, rb) = tokio::join!(a.try_read_content(path), b.try_read_content(path));
    assert_eq!(ra.unwrap(), "unsaved");
    assert_eq!(rb.unwrap(), "unsaved");
    assert_eq!(a.buffer_divergences(10).unwrap().count, 1);
}

#[tokio::test]
async fn a_failed_marker_write_fails_the_edit_and_writes_no_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/x.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    cache.try_read_content(path).await.unwrap();
    fail_marker(&cache, "INSERT");
    cache.create_or_replace(path, "edit", PrincipalId::system()).await.unwrap();
    let err = cache.mark_dirty(path).expect_err("the edit must fail loudly");
    assert!(err.contains("marker fault"), "{err}");
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
}

#[tokio::test]
async fn a_failed_first_row_write_fails_the_edit_but_the_marker_stands_and_a_restart_recovers_it() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/x2.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    cache.try_read_content(path).await.unwrap();
    fail_buffers(&cache, "INSERT", "file_buffers");
    cache.create_or_replace(path, "the edit", PrincipalId::system()).await.unwrap();
    let err = cache.mark_dirty(path).expect_err("the edit must fail loudly");
    assert!(err.contains("buffer fault"), "{err}");
    assert!(marker(&cache, path));
    assert!(row(&cache, path).is_none());
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "the edit");
    assert!(cold.swap_recovered(path));
    assert_eq!(cold.buffer_divergences(10).unwrap().recent[0].kind, "row_missing");
}

#[tokio::test]
async fn a_failed_row_update_fails_the_edit_and_a_restart_recovers_the_newer_text() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/y.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    fail_buffers(&cache, "UPDATE", "file_buffers");
    cache.create_or_replace(path, "second", PrincipalId::system()).await.unwrap();
    let err = cache.mark_dirty(path).expect_err("must fail loudly");
    assert!(err.contains("buffer fault"), "{err}");
    assert_eq!(row_text(&cache, path).as_deref(), Some("first"));
    assert!(marker(&cache, path));
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "second");
    assert_eq!(cold.buffer_divergences(10).unwrap().recent[0].kind, "text_differs");
}

#[tokio::test]
async fn a_failed_marker_delete_fails_the_flush_and_keeps_marker_and_row_together() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/z.md";
    dirty(&vfs, &cache, path, "disk", "edited").await;
    fail_marker(&cache, "DELETE");
    let err = cache.flush_one(path).await.expect_err("the flush must report the failure");
    assert!(err.to_string().contains("marker fault"), "{err}");
    assert!(row(&cache, path).is_some());
    assert!(marker(&cache, path));
}

#[tokio::test]
async fn a_failed_row_delete_does_not_fail_the_flush_and_the_next_start_deletes_the_orphan() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/z2.md";
    dirty(&vfs, &cache, path, "disk", "edited").await;
    fail_buffers(&cache, "DELETE", "file_buffers");
    cache.flush_one(path).await.expect("the marker is gone and the text is on disk");
    assert!(!marker(&cache, path));
    assert!(row(&cache, path).is_some(), "an orphan row remains");
    cache.buffers_for_test().lock().conn_for_test().execute_batch("DROP TRIGGER fault;").unwrap();
    let next = restart(cache, &blocks, &vfs, &db);
    assert!(next.buffers_for_test().lock().list_paths().unwrap().is_empty());
}

#[tokio::test]
async fn recording_a_buffer_does_not_take_the_kernel_database_lock() {
    let (vfs, _blocks, db, cache) = setup().await;
    let path = "/work/k.md";
    dirty(&vfs, &cache, path, "disk", "one").await;
    cache.create_or_replace(path, "two", PrincipalId::system()).await.unwrap();
    let cache = Arc::new(cache);
    let held = db.lock();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let cache = cache.clone();
        std::thread::spawn(move || {
            tx.send(cache.record_buffer_row(path)).unwrap();
        })
    };
    let done = rx.recv_timeout(std::time::Duration::from_secs(5));
    drop(held);
    worker.join().unwrap();
    done.expect("the buffer write waited on the kernel database lock").unwrap();
    assert_eq!(row_text(&cache, path).as_deref(), Some("two"));
}

#[tokio::test]
async fn buffers_db_sits_beside_kernel_db() {
    let (vfs, _blocks, db, cache) = setup().await;
    dirty(&vfs, &cache, "/work/w.md", "disk", "edit").await;
    let beside = BuffersDb::path_beside(&db.lock().file_path().unwrap());
    assert_eq!(beside.file_name().unwrap(), "buffers.db");
    assert!(beside.exists());
}

#[tokio::test]
async fn a_row_with_no_marker_is_deleted_when_the_cache_is_built() {
    let (vfs, blocks, db, cache) = setup().await;
    dirty(&vfs, &cache, "/work/kept.md", "disk", "kept").await;
    cache.buffers_for_test().lock().upsert(&crate::buffers_db::BufferWrite {
        path: "/work/orphan.md",
        buffer_id: b"x",
        context_id: b"x",
        text: "orphan",
        text_hash: "h",
        base_hash: None,
        base_generation: None,
    }).unwrap();
    let next = restart(cache, &blocks, &vfs, &db);
    assert_eq!(next.buffers_for_test().lock().list_paths().unwrap(), ["/work/kept.md"]);
}

#[tokio::test]
async fn an_unopenable_or_newer_buffers_db_is_a_construction_error_naming_the_path() {
    for (bytes, expect) in [
        (b"not a database, just enough bytes to be taken for a corrupt header of one".to_vec(), "buffers.db"),
        (Vec::new(), "99"),
    ] {
        let db = tmp_db();
        let beside = BuffersDb::path_beside(&db.lock().file_path().unwrap());
        if bytes.is_empty() {
            rusqlite::Connection::open(&beside).unwrap().execute_batch("PRAGMA user_version = 99;").unwrap();
        } else {
            std::fs::write(&beside, bytes).unwrap();
        }
        let blocks = shared_block_store(PrincipalId::system());
        let err = FileDocumentCache::try_new(blocks, Arc::new(MountTable::new()), db)
            .err()
            .expect("must refuse to start");
        assert!(err.contains("buffers.db") && err.contains(expect), "{err}");
    }
}

#[tokio::test]
async fn an_oversize_buffer_stores_no_text_and_recovers_without_a_divergence() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/big.txt";
    let big = "z".repeat(ROW_TEXT_LIMIT + 1);
    dirty(&vfs, &cache, path, "disk", &big).await;
    let r = row(&cache, path).unwrap();
    assert_eq!(r.text, None);
    assert_eq!(r.text_len, big.len() as u64);
    assert_eq!(r.text_hash, crate::buffers_db::text_hash(&big));
    let cold = restart(cache, &blocks, &vfs, &db);
    assert_eq!(cold.try_read_content(path).await.unwrap().len(), big.len());
    assert_eq!(cold.buffer_divergences(10).unwrap().count, 0);
    // A different oversize text under the same length is still caught by hash.
    let other = "y".repeat(ROW_TEXT_LIMIT + 1);
    cold.buffers_for_test().lock().conn_for_test().execute(
        "UPDATE file_buffers SET text_hash = ?2 WHERE path = ?1",
        rusqlite::params![path, crate::buffers_db::text_hash(&other)],
    ).unwrap();
    let again = restart(cold, &blocks, &vfs, &db);
    again.try_read_content(path).await.unwrap();
    assert_eq!(again.buffer_divergences(10).unwrap().count, 1);
}
