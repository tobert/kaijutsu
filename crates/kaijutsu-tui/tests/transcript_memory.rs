//! What a frame allocates does not grow with the text it does not draw.
//!
//! A separate binary because the measurement replaces the global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use kaijutsu_client::ContextMirror;
use kaijutsu_tui::app::{App, ContextView};
use kaijutsu_tui::render::transcript_window;
use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder, ContextId, PrincipalId, Role, Status};

struct Counting;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

fn count(bytes: usize) {
    // A thread that is shutting down has no counter left to add to.
    let _ = ALLOCATED.try_with(|total| total.set(total.get() + bytes));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_frame_does_not_copy_the_bodies_of_blocks_it_does_not_draw() {
    const BODY: usize = 8 * 1024 * 1024;
    let context = ContextId::new();
    let author = PrincipalId::new();
    let block = |seq: u64, content: String| {
        BlockSnapshotBuilder::new(BlockId::new(context, author, seq), BlockKind::Text)
            .role(Role::User)
            .status(Status::Done)
            .content(content)
            .build()
    };
    // One long block far above the window, then enough short ones to fill it.
    let mut blocks = vec![block(1, "a long line of words\n".repeat(BODY / 21))];
    blocks.extend((2..60).map(|seq| block(seq, format!("short line {seq}"))));

    let mut app = App::new("amy");
    let mut mirror = ContextMirror::new(context);
    mirror.apply_snapshot(blocks, 0).unwrap();
    app.views.insert(context, ContextView::new(mirror));
    app.switch_to(context);

    // The first frame wraps every block into the cache.
    let first = transcript_window(&mut app, 80, 24);
    assert_eq!(first.len(), 24);

    let before = ALLOCATED.with(Cell::get);
    let second = transcript_window(&mut app, 80, 24);
    let spent = ALLOCATED.with(Cell::get) - before;

    assert_eq!(second, first);
    assert!(spent < BODY / 2, "a cached frame allocated {spent} bytes beside a {BODY}-byte block");
}
