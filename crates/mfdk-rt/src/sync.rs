//! The atomics and cells of the lock-free structures, from loom when the
//! crate is built with `--cfg loom` so loom checks every interleaving.

#[cfg(loom)]
pub(crate) use loom::cell::UnsafeCell;
#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicU64, Ordering, fence};

#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicU64, Ordering, fence};

/// An atomic on its own 128-byte line, the cache line of some arm64 cores,
/// so a value one thread writes shares no line with another's.
#[repr(align(128))]
#[derive(Debug)]
pub(crate) struct Padded(pub(crate) AtomicU64);

/// `std`'s cell with loom's access API.
#[cfg(not(loom))]
#[derive(Debug)]
pub(crate) struct UnsafeCell<T>(std::cell::UnsafeCell<T>);

#[cfg(not(loom))]
impl<T> UnsafeCell<T> {
    pub(crate) fn new(value: T) -> Self {
        UnsafeCell(std::cell::UnsafeCell::new(value))
    }

    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}
