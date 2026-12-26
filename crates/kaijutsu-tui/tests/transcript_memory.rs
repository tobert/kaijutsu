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

const BODY: usize = 8 * 1024 * 1024;

/// What the second frame over `bodies` allocates, one block per body, and the
/// rows it draws. The first frame wraps every block into the cache.
fn cached_frame(bodies: Vec<String>) -> (usize, Vec<String>) {
    let context = ContextId::new();
    let author = PrincipalId::new();
    let blocks = (1..)
        .zip(bodies)
        .map(|(seq, content)| {
            BlockSnapshotBuilder::new(BlockId::new(context, author, seq), BlockKind::Text)
                .role(Role::User)
                .status(Status::Done)
                .content(content)
                .build()
        })
        .collect();

    let mut app = App::new("amy");
    let mut mirror = ContextMirror::new(context);
    mirror.apply_snapshot(blocks, 0).unwrap();
    app.views.insert(context, ContextView::new(mirror));
    app.switch_to(context);

    let first = transcript_window(&mut app, 80, 24);
    assert_eq!(first.len(), 24);

    let before = ALLOCATED.with(Cell::get);
    let second = transcript_window(&mut app, 80, 24);
    let spent = ALLOCATED.with(Cell::get) - before;

    assert_eq!(second, first);
    let drawn = second.iter().map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
    (spent, drawn)
}

fn long_body() -> String {
    "a long line of words\n".repeat(BODY / 21)
}

#[test]
fn a_frame_does_not_copy_the_bodies_of_blocks_it_does_not_draw() {
    // One long block far above the window, then enough short ones to fill it.
    let mut bodies = vec![long_body()];
    bodies.extend((2..60).map(|seq| format!("short line {seq}")));
    let (spent, drawn) = cached_frame(bodies);
    assert!(!drawn.iter().any(|row| row.contains("long line")), "{drawn:?}");
    assert!(spent < BODY / 2, "a cached frame allocated {spent} bytes beside a {BODY}-byte block");
}

#[test]
fn a_frame_copies_only_the_rows_shown_of_a_block_taller_than_the_window() {
    let (spent, drawn) = cached_frame(vec![long_body()]);
    let shown = drawn.iter().filter(|row| row.contains("a long line of words")).count();
    assert!(shown >= 20, "the window shows the block: {drawn:?}");
    assert!(spent < BODY / 2, "a cached frame allocated {spent} bytes drawing part of a {BODY}-byte block");
}
