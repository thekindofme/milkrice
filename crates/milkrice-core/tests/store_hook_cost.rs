//! With no change hook set, raising a change must cost nothing: no allocation, no lock. Its own
//! test binary, because counting allocations needs a global allocator.
use milkrice_core::store::Store;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        // SAFETY: forwards the caller's layout unchanged to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `alloc` above, which is the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn no_hook_means_no_work() {
    let dir = std::env::temp_dir().join(format!("milkrice-test-hook-cost-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let s = Store::open(&dir.join("t.sqlite")).unwrap();
    const N: u32 = 100_000;
    let before = ALLOCS.with(|n| n.get());
    let t = Instant::now();
    for _ in 0..N {
        s.notify_changed(std::hint::black_box("m-cost"));
    }
    let per_call = t.elapsed() / N;
    assert_eq!(ALLOCS.with(|n| n.get()) - before, 0, "raising a change with no hook allocated");
    println!("raising a change with no hook: {per_call:?} per call");
    // The target is 100 ns; timing fails only beyond 3x so a busy CI machine doesn't flake.
    assert!(per_call.as_nanos() < 300, "{per_call:?} per call, target 100 ns");
    let _ = std::fs::remove_dir_all(&dir); // best effort: it's a temp folder
}
