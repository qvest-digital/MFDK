//! The kernel's TAI offset, and the check that libmxl's clock is the
//! kernel's `CLOCK_TAI`.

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

/// `tai_ns - realtime_ns` rounded to the nearest whole second.
fn whole_seconds(tai_ns: u64, realtime_ns: u128) -> i64 {
    let difference = i128::from(tai_ns) - realtime_ns as i128;
    (difference + 500_000_000).div_euclid(1_000_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::{ClockStatus, whole_seconds};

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
}
