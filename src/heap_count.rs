//! Test allocator that counts heap operations per thread, to check that
//! streaming works on preallocated buffers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn count() {
    // fails only while the thread ends
    let _ = COUNT.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: passes everything on to the system allocator
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Allocations, reallocations and frees by Rust code on this thread while
/// `f` runs (not those inside C libraries).
pub fn heap_operations(f: impl FnOnce()) -> u64 {
    let before = COUNT.with(Cell::get);
    f();
    COUNT.with(Cell::get) - before
}

#[test]
fn counts() {
    assert_eq!(heap_operations(|| drop(std::hint::black_box(vec![1u8]))), 2);
    assert_eq!(heap_operations(|| ()), 0);
}
