//! The no-allocation gate of RT code: a test binary installs [`Counting`]
//! as its global allocator and runs an RT entry point inside [`rt`], which
//! counts the allocations and frees the calling thread makes meanwhile.
//! Other threads, and the thread outside [`rt`], are not counted.
//!
//! ```
//! use mfdk_rt::gate::{Counting, rt};
//!
//! #[global_allocator]
//! static ALLOC: Counting = Counting;
//!
//! fn main() {
//!     let mut v = Vec::with_capacity(4);
//!     let ((), allocations) = rt(|| v.push(1));
//!     assert_eq!(allocations, 0);
//!     let ((), allocations) = rt(|| drop(std::hint::black_box(vec![1u8; 8])));
//!     assert_eq!(allocations, 2);
//! }
//! ```
//!
//! Built with `RUSTFLAGS="-Zsanitizer=realtime --cfg mfdk_rtsan"` on a
//! nightly toolchain, [`rt`] is also a nonblocking function for
//! RealtimeSanitizer, which aborts the process on an allocation, a lock,
//! a sleep or another blocking call inside it, and names the call.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

/// The system allocator, counting what [`rt`] runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counting;

fn note() {
    // A thread being torn down has no counter left; it is not inside `rt`.
    let _ = INSIDE.try_with(|inside| {
        if inside.get() {
            COUNT.with(|c| c.set(c.get().saturating_add(1)));
        }
    });
}

// SAFETY: every call forwards to the system allocator with the caller's
// arguments; counting touches only const-initialised thread-locals, which
// never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller's contract is the system allocator's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note();
        // SAFETY: as above.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: as above.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Runs `f` as RT code on the calling thread and returns its result and
/// the allocations and frees it made, counted when [`Counting`] is the
/// global allocator.
#[cfg_attr(mfdk_rtsan, sanitize(realtime = "nonblocking"))]
pub fn rt<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let (inside, before) = (Inside(INSIDE.replace(true)), COUNT.get());
    let r = f();
    drop(inside);
    (r, COUNT.get().saturating_sub(before))
}

/// Restores whether the thread was inside [`rt`], also when `f` unwinds.
struct Inside(bool);

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.set(self.0);
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    use super::*;

    #[global_allocator]
    static ALLOC: Counting = Counting;

    // The gate fails RT code that allocates or frees, and passes code
    // that works in memory allocated before.
    #[test]
    fn allocations_and_frees_inside_are_counted() {
        let ((), n) = rt(|| drop(black_box(vec![1u8; 64])));
        assert_eq!(n, 2);
        let mut v = Vec::with_capacity(16);
        let ((), n) = rt(|| v.extend_from_slice(&[1u8; 16]));
        assert_eq!(n, 0);
        let ((), n) = rt(|| v.push(2));
        assert_eq!(n, 1, "the push outgrows the capacity");
        let ((), n) = rt(|| drop(v));
        assert_eq!(n, 1);
    }

    #[test]
    fn nothing_outside_counts() {
        drop(black_box(vec![1u8; 64]));
        let ((), n) = rt(|| ());
        assert_eq!(n, 0);
    }

    // A panic inside leaves the thread outside again: what it allocates
    // after does not count.
    #[test]
    fn a_panic_inside_ends_the_count() {
        let unwound = std::panic::catch_unwind(|| rt(|| -> u8 { panic!("inside") }));
        assert!(unwound.is_err());
        assert!(!INSIDE.get());
    }
}
