//! The kernel's TAI offset, the check that libmxl's clock is the kernel's
//! `CLOCK_TAI`, and the detection of steps of that clock.

use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::Mxl;

/// TAI - UTC in seconds, as it has stood since 2017-01-01.
pub const TAI_UTC_OFFSET_S: i32 = 37;

/// The TAI offsets of the kernel and of libmxl's clock. Neither refuses
/// anything; both are reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockStatus {
    /// TAI - UTC in whole seconds as the kernel holds it, read with
    /// `adjtimex`. A kernel whose time daemon does not set it holds 0, and
    /// its `CLOCK_TAI` equals `CLOCK_REALTIME`.
    pub kernel_tai_offset_s: i32,
    /// libmxl's clock minus `CLOCK_REALTIME`, in whole seconds.
    pub clock_offset_s: i64,
}

impl ClockStatus {
    /// Reads the kernel's TAI offset and measures libmxl's clock against
    /// `CLOCK_REALTIME`.
    pub fn read(mxl: &Mxl) -> io::Result<ClockStatus> {
        // SAFETY: timex holds integers only, so all zeroes is a valid value.
        let mut timex: libc::timex = unsafe { std::mem::zeroed() };
        // SAFETY: `timex` is valid and writable for the call; modes 0 reads
        // the kernel's state and changes nothing.
        if unsafe { libc::adjtimex(&mut timex) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let realtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(ClockStatus {
            kernel_tai_offset_s: timex.tai,
            clock_offset_s: whole_seconds(mxl.now(), realtime.as_nanos()),
        })
    }

    /// libmxl's clock is the kernel's `CLOCK_TAI`: its offset from
    /// `CLOCK_REALTIME` is the kernel's TAI offset.
    pub fn clock_is_tai(&self) -> bool {
        self.clock_offset_s == i64::from(self.kernel_tai_offset_s)
    }

    /// The kernel's TAI offset is [`TAI_UTC_OFFSET_S`]. Processes on nodes
    /// at different offsets place the same index whole seconds apart.
    pub fn offset_is_current(&self) -> bool {
        self.kernel_tai_offset_s == TAI_UTC_OFFSET_S
    }
}

/// libmxl's clock read once, between two reads of `CLOCK_MONOTONIC_RAW`,
/// which no time daemon slews, all in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub monotonic_before: u64,
    pub tai: u64,
    pub monotonic_after: u64,
}

impl Reading {
    pub fn read(mxl: &Mxl) -> io::Result<Reading> {
        Reading::around(|| mxl.now())
    }

    /// `now`, the TAI clock as the caller reads it, called once between two
    /// reads of `CLOCK_MONOTONIC_RAW`.
    pub fn around(now: impl FnOnce() -> u64) -> io::Result<Reading> {
        let monotonic_before = monotonic()?;
        let tai = now();
        let monotonic_after = monotonic()?;
        Ok(Reading {
            monotonic_before,
            tai,
            monotonic_after,
        })
    }

    /// How long the bracket took: the reading's uncertainty.
    pub fn width(&self) -> u64 {
        self.monotonic_after.saturating_sub(self.monotonic_before)
    }

    /// The most the TAI clock can have moved against the monotonic one since
    /// `earlier`, either way, in ns: what the two readings show and half of
    /// each one's bracket.
    ///
    /// ```
    /// use mfdk_time::Reading;
    /// let at = |monotonic_before, tai, width| Reading {
    ///     monotonic_before,
    ///     tai,
    ///     monotonic_after: monotonic_before + width,
    /// };
    /// assert_eq!(at(1_000, 700, 0).moved(&at(0, 0, 0)), 300);
    /// assert_eq!(at(1_000, 1_020, 40).moved(&at(0, 0, 0)), 20);
    /// ```
    pub fn moved(&self, earlier: &Reading) -> u64 {
        let tai = i128::from(self.tai) - i128::from(earlier.tai);
        let shown = (tai - (self.midpoint() - earlier.midpoint())).unsigned_abs();
        let unsure = (self.width() + earlier.width()) / 2;
        u64::try_from(shown).map_or(u64::MAX, |s| s.saturating_add(unsure))
    }

    fn midpoint(&self) -> i128 {
        (i128::from(self.monotonic_before) + i128::from(self.monotonic_after)) / 2
    }
}

fn monotonic() -> io::Result<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is valid and writable for the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let ns = i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec);
    u64::try_from(ns).map_err(io::Error::other)
}

/// Sleeps `ns` on `CLOCK_MONOTONIC`, which a step of `CLOCK_TAI` does not
/// move, so a step during the sleep neither lengthens nor shortens it.
///
/// ```
/// let before = std::time::Instant::now();
/// mfdk_time::sleep_monotonic(1_000_000);
/// assert!(before.elapsed() >= std::time::Duration::from_millis(1));
/// ```
pub fn sleep_monotonic(ns: u64) {
    let mut left = libc::timespec {
        tv_sec: (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    };
    let left: *mut libc::timespec = &mut left;
    // A signal ends the sleep early with the time left, which is slept
    // again.
    // SAFETY: `left` is valid for reads and writes for the call, which
    // reads the request from it and writes the time left back.
    while crate::rtsan::allow(|| unsafe {
        libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, left, left)
    }) == libc::EINTR
    {}
}

/// A step of the TAI clock against `CLOCK_MONOTONIC_RAW` between two wakes:
/// how far it jumped ahead or back, in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Forward(u64),
    Backward(u64),
}

/// Compares the TAI clock's advance with the monotonic clock's from one
/// wake to the next. A difference larger than the allowance plus the
/// wider of the two brackets is a step, so a slow read is never one.
#[derive(Clone, Debug, Default)]
pub struct Steps {
    last: Option<Reading>,
    count: u64,
}

impl Steps {
    /// Takes the reading of a wake. `allowance` is `min(tau, g/2)` on an
    /// engine's scheduler.
    ///
    /// ```
    /// use mfdk_time::{Reading, Step, Steps};
    /// let at = |mono: u64, tai: u64| Reading {
    ///     monotonic_before: mono,
    ///     tai,
    ///     monotonic_after: mono + 2_000,
    /// };
    /// let mut steps = Steps::default();
    /// assert_eq!(steps.wake(at(0, 5_000_000), 3_000_000), None);
    /// // 20 ms later on CLOCK_MONOTONIC_RAW, 30 ms later on CLOCK_TAI.
    /// let step = steps.wake(at(20_000_000, 35_000_000), 3_000_000);
    /// assert_eq!(step, Some(Step::Forward(10_000_000)));
    /// assert_eq!(steps.count(), 1);
    /// ```
    pub fn wake(&mut self, reading: Reading, allowance: u64) -> Option<Step> {
        let last = self.last.replace(reading)?;
        let tai = i128::from(reading.tai) - i128::from(last.tai);
        let monotonic = reading.midpoint() - last.midpoint();
        let jump = tai - monotonic;
        let limit = i128::from(allowance) + i128::from(reading.width().max(last.width()));
        if jump.abs() <= limit {
            return None;
        }
        self.count = self.count.saturating_add(1);
        let by = u64::try_from(jump.unsigned_abs()).unwrap_or(u64::MAX);
        Some(if jump > 0 {
            Step::Forward(by)
        } else {
            Step::Backward(by)
        })
    }

    /// The steps detected so far.
    pub fn count(&self) -> u64 {
        self.count
    }
}

/// `tai_ns - realtime_ns` rounded to the nearest whole second.
fn whole_seconds(tai_ns: u64, realtime_ns: u128) -> i64 {
    let difference = i128::from(tai_ns) - realtime_ns as i128;
    (difference + 500_000_000).div_euclid(1_000_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::{ClockStatus, Reading, Step, Steps, whole_seconds};

    const S: u64 = 1_000_000_000;
    const NOW: u64 = 1_798_761_600 * S;

    #[test]
    fn the_offset_is_the_difference_rounded_to_whole_seconds() {
        // libmxl's clock is read after CLOCK_REALTIME, so the difference
        // carries the time between the two reads.
        assert_eq!(whole_seconds(NOW + 37 * S + 2_000, NOW.into()), 37);
        assert_eq!(whole_seconds(NOW + 2_000, NOW.into()), 0);
        assert_eq!(whole_seconds(NOW + 37 * S - 2_000, NOW.into()), 37);
        assert_eq!(whole_seconds(NOW - 2_000, NOW.into()), 0);
        assert_eq!(whole_seconds(NOW + S / 2 - 1, NOW.into()), 0);
        assert_eq!(whole_seconds(NOW + S / 2, NOW.into()), 1);
        assert_eq!(whole_seconds(NOW - 37 * S, NOW.into()), -37);
    }

    #[test]
    fn a_kernel_without_a_tai_offset_is_reported_and_its_clock_is_still_tai() {
        let status = ClockStatus {
            kernel_tai_offset_s: 0,
            clock_offset_s: 0,
        };
        assert!(status.clock_is_tai());
        assert!(!status.offset_is_current());
    }

    #[test]
    fn a_clock_off_the_kernel_tai_offset_is_not_tai() {
        // A clock that adds a fixed 37 s to CLOCK_REALTIME on a kernel
        // holding no offset.
        let fixed = ClockStatus {
            kernel_tai_offset_s: 0,
            clock_offset_s: 37,
        };
        assert!(!fixed.clock_is_tai());
        // CLOCK_REALTIME on a kernel holding the offset.
        let utc = ClockStatus {
            kernel_tai_offset_s: 37,
            clock_offset_s: 0,
        };
        assert!(!utc.clock_is_tai());
        assert!(utc.offset_is_current());
    }

    const MS: u64 = 1_000_000;

    fn at(monotonic: u64, width: u64, tai: u64) -> Reading {
        Reading {
            monotonic_before: monotonic,
            tai,
            monotonic_after: monotonic + width,
        }
    }

    #[test]
    fn a_jump_beyond_the_allowance_and_the_wider_bracket_is_a_step() {
        let mut steps = Steps::default();
        steps.wake(at(0, 0, 1_000 * MS), 3 * MS);
        // The bracket is 1 ms wide: 4 ms ahead of the monotonic clock is no
        // step yet.
        let tai = 1_000 * MS + 20 * MS + MS / 2 + 4 * MS;
        assert_eq!(steps.wake(at(20 * MS, MS, tai), 3 * MS), None);
        // 2 ms wide: 5 ms back is none, a nanosecond more is one.
        let mut after = steps.clone();
        assert_eq!(
            steps.wake(at(40 * MS, 2 * MS, tai + 20 * MS + MS / 2 - 5 * MS), 3 * MS),
            None
        );
        assert_eq!(
            after.wake(
                at(40 * MS, 2 * MS, tai + 20 * MS + MS / 2 - 5 * MS - 1),
                3 * MS
            ),
            Some(Step::Backward(5 * MS + 1))
        );
        assert_eq!((steps.count(), after.count()), (0, 1));
    }

    // A slow read is no step: its bracket widens the allowance by as much
    // as it could have moved the reading.
    #[test]
    fn a_slow_read_is_not_a_step() {
        let mut steps = Steps::default();
        steps.wake(at(0, 1_000, 0), MS / 2);
        assert_eq!(
            steps.wake(at(20 * MS, 4 * MS, 20 * MS + 4 * MS), MS / 2),
            None
        );
        let mut strict = Steps::default();
        strict.wake(at(0, 1_000, 0), MS / 2);
        assert!(
            strict
                .wake(at(20 * MS, 1_000, 20 * MS + 4 * MS), MS / 2)
                .is_some()
        );
    }
}
