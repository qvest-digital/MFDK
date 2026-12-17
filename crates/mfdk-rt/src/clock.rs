//! The clock a host reads and sleeps on: libmxl's TAI clock in a process.

use mfdk_time::Mxl;

/// TAI nanoseconds, and a sleep until one of them.
pub trait Clock: Sync {
    fn now(&self) -> u64;
    fn sleep_until(&self, t: u64);
}

impl Clock for Mxl<'_> {
    fn now(&self) -> u64 {
        Mxl::now(self)
    }

    fn sleep_until(&self, t: u64) {
        Mxl::sleep_until(self, t)
    }
}
