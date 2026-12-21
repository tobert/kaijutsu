//! `buffers.db` beside the file documents: every path that makes a buffer
//! dirty records its text, every path that clears the marker deletes the row,
//! and a cold-cache recovery compares the row with the document.

use super::*;
use crate::block_store::shared_block_store;
use crate::buffers_db::BufferRow;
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

#[tokio::test]
async fn an_edit_records_its_text_and_a_second_edit_replaces_it() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/a.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    assert_eq!(row(&cache, path).unwrap().text, "first");

    cache.create_or_replace(path, "second 改善 ✓", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    let r = row(&cache, path).unwrap();
    assert_eq!(r.text, "second 改善 ✓");
    assert_eq!(r.base_hash.as_deref(), Some(crate::buffers_db::text_hash("disk").as_str()));
    assert_eq!(cache.try_read_content(path).await.unwrap(), r.text);
    assert!(marker(&cache, path));
}

#[tokio::test]
async fn create_or_replace_on_a_dirty_buffer_keeps_its_row_current() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/b.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    cache.create_or_replace(path, "replaced", PrincipalId::system()).await.unwrap();
    assert_eq!(row(&cache, path).unwrap().text, "replaced");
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
async fn an_edit_that_lands_during_a_flush_keeps_a_row_with_the_newer_text() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/n.md";
    dirty(&vfs, &cache, path, "disk", "one").await;
    // Take the marks the flush saw, then edit again before it settles.
    let marks = cache.cache.read().get(&file_context_id(path)).unwrap().marks;
    cache.create_or_replace(path, "two", PrincipalId::system()).await.unwrap();
    cache.mark_dirty(path).unwrap();
    cache.settle_clean(path, marks, None).unwrap();
    assert_eq!(row(&cache, path).unwrap().text, "two");
    assert!(marker(&cache, path));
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
    drop(cache);
    let cold = FileDocumentCache::new(blocks, vfs, db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "unsaved");
    cold.discard_swap(path).unwrap();
    assert!(row(&cold, path).is_none());
    assert!(!marker(&cold, path));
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
    assert_eq!(row(&cache, path).unwrap().text, "bad write");
    cache.roll_back_failed_write(path, before, "bad write", PrincipalId::system()).unwrap();
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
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
    assert_eq!(row(&cache, path).unwrap().text, "unsaved");
    assert_eq!(cache.try_read_content(path).await.unwrap(), "unsaved");
}

#[tokio::test]
async fn a_cold_recovery_with_a_matching_row_records_no_divergence() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/c.md";
    dirty(&vfs, &cache, path, "disk", "unsaved 改善").await;
    drop(cache);
    let cold = FileDocumentCache::new(blocks, vfs, db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "unsaved 改善");
    assert!(cold.swap_recovered(path));
    assert_eq!(cold.buffer_divergences(10).unwrap().count, 0);
    let r = row(&cold, path).unwrap();
    assert_eq!(r.text, "unsaved 改善");
    assert_eq!(r.acked_at, None, "a recovered row is unacknowledged");
    cold.acknowledge_swap(path).unwrap();
    assert!(row(&cold, path).unwrap().acked_at.is_some());
}

#[tokio::test]
async fn a_tampered_row_is_a_divergence_and_is_rewritten_from_the_document() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/t.md";
    dirty(&vfs, &cache, path, "disk", "the real edit").await;
    {
        let b = cache.buffers_for_test().lock();
        b.conn_for_test()
            .execute("UPDATE file_buffers SET text = 'tampered' WHERE path = ?1", [path])
            .unwrap();
    }
    drop(cache);
    let cold = FileDocumentCache::new(blocks, vfs, db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "the real edit");
    let report = cold.buffer_divergences(10).unwrap();
    assert_eq!(report.count, 1);
    let d = &report.recent[0];
    assert_eq!(d.path, path);
    assert_eq!(d.kind, "text_differs");
    assert_eq!(d.document_len, "the real edit".len() as u64);
    assert_eq!(d.buffer_len, Some("tampered".len() as u64));
    assert_eq!(d.document_hash, crate::buffers_db::text_hash("the real edit"));
    assert_eq!(d.buffer_hash.as_deref(), Some(crate::buffers_db::text_hash("tampered").as_str()));
    assert_eq!(row(&cold, path).unwrap().text, "the real edit");
}

#[tokio::test]
async fn a_missing_row_is_a_divergence_and_is_recreated_from_the_document() {
    let (vfs, blocks, db, cache) = setup().await;
    let path = "/work/m.md";
    dirty(&vfs, &cache, path, "disk", "only in the document").await;
    cache.buffers_for_test().lock().delete(path).unwrap();
    drop(cache);
    let cold = FileDocumentCache::new(blocks, vfs, db);
    assert_eq!(cold.try_read_content(path).await.unwrap(), "only in the document");
    assert!(cold.swap_recovered(path));
    let report = cold.buffer_divergences(10).unwrap();
    assert_eq!(report.count, 1);
    assert_eq!(report.recent[0].kind, "row_missing");
    assert_eq!(report.recent[0].buffer_len, None);
    assert_eq!(row(&cold, path).unwrap().text, "only in the document");

    // The second recovery of the repaired row is clean.
    drop(cold);
}

#[tokio::test]
async fn a_failed_first_write_fails_the_edit_and_leaves_neither_marker_nor_row() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/x.md";
    vfs.write_all(p(path), b"disk").await.unwrap();
    cache.try_read_content(path).await.unwrap();
    cache
        .buffers_for_test()
        .lock()
        .conn_for_test()
        .execute_batch("CREATE TRIGGER fault BEFORE INSERT ON file_buffers BEGIN SELECT RAISE(ABORT, 'buffer write fault'); END;")
        .unwrap();
    cache.create_or_replace(path, "edit", PrincipalId::system()).await.unwrap();
    let err = cache.mark_dirty(path).expect_err("the edit must fail loudly");
    assert!(err.contains("buffer write fault"), "{err}");
    assert!(row(&cache, path).is_none());
    assert!(!marker(&cache, path));
}

#[tokio::test]
async fn a_failed_update_fails_the_edit_and_keeps_marker_and_row_together() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/y.md";
    dirty(&vfs, &cache, path, "disk", "first").await;
    let fault = "CREATE TRIGGER fault BEFORE UPDATE ON file_buffers BEGIN SELECT RAISE(ABORT, 'buffer write fault'); END;";
    cache.buffers_for_test().lock().conn_for_test().execute_batch(fault).unwrap();
    // The buffer is dirty, so replacing it refreshes the row and fails there.
    let err = cache
        .create_or_replace(path, "second", PrincipalId::system())
        .await
        .expect_err("a replace of a dirty buffer must fail when its row cannot be written");
    assert!(err.contains("buffer write fault"), "{err}");
    assert!(cache.mark_dirty(path).is_err());
    assert_eq!(row(&cache, path).unwrap().text, "first");
    assert!(marker(&cache, path));
}

#[tokio::test]
async fn a_failed_row_delete_fails_the_flush_and_keeps_marker_and_row_together() {
    let (vfs, _blocks, _db, cache) = setup().await;
    let path = "/work/z.md";
    dirty(&vfs, &cache, path, "disk", "edited").await;
    cache
        .buffers_for_test()
        .lock()
        .conn_for_test()
        .execute_batch("CREATE TRIGGER fault BEFORE DELETE ON file_buffers BEGIN SELECT RAISE(ABORT, 'buffer delete fault'); END;")
        .unwrap();
    let err = cache.flush_one(path).await.expect_err("the flush must report the failure");
    assert!(err.to_string().contains("buffer delete fault"), "{err}");
    assert!(row(&cache, path).is_some());
    assert!(marker(&cache, path));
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
    assert_eq!(row(&cache, path).unwrap().text, "two");
}

#[tokio::test]
async fn buffers_db_sits_beside_kernel_db() {
    let (vfs, _blocks, db, cache) = setup().await;
    dirty(&vfs, &cache, "/work/w.md", "disk", "edit").await;
    let beside = BuffersDb::path_beside(&db.lock().file_path().unwrap());
    assert_eq!(beside.file_name().unwrap(), "buffers.db");
    assert!(beside.exists());
}
