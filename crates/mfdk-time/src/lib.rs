//! Index and time math on the MXL timeline, and the TAI clock.
//!
//! An index at a [`Rate`] counts periods of that rate from the SMPTE ST
//! 2059 epoch; a time is TAI nanoseconds since that epoch. libmxl's two
//! conversions between them are the only index math: [`IndexMath`]
//! composes every other operation from them, and [`Mxl`] calls libmxl
//! for them. The `harness` feature adds a copy of the two conversions for
//! the offline test harness, which runs without libmxl.
//!
//! ```no_run
//! use mfdk_time::{IndexMath, Mxl, Rate};
//! use mxl_sys::Libmxl;
//!
//! // SAFETY: the path names libmxl, whose initialisers need nothing from
//! // the caller.
//! let libmxl = unsafe { Libmxl::new("/opt/mxl/lib/libmxl.so.1") }?;
//! let mxl = Mxl::new(&libmxl);
//! let rate = Rate::new(50, 1).unwrap();
//! let next = mxl.first_index_from(rate, mxl.now());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod rtsan {
    //! RealtimeSanitizer scopes. Built with `-Zsanitizer=realtime --cfg
    //! mfdk_rtsan`, RealtimeSanitizer aborts on a blocking call inside a
    //! nonblocking function; [`allow`] takes one call whose blocking is
    //! bounded, such as a sleep or a commit's wake of its readers, out of
    //! that check. Any other build runs it unchanged.

    #[cfg(mfdk_rtsan)]
    unsafe extern "C" {
        fn __rtsan_disable();
        fn __rtsan_enable();
    }

    /// Runs `f` with RealtimeSanitizer's checks off on this thread, and
    /// returns its result.
    ///
    /// ```
    /// assert_eq!(mfdk_time::rtsan::allow(|| 6 * 7), 42);
    /// ```
    #[inline(always)]
    pub fn allow<R>(f: impl FnOnce() -> R) -> R {
        #[cfg(mfdk_rtsan)]
        {
            /// Enables the checks again, also when `f` unwinds.
            struct Enable;
            impl Drop for Enable {
                fn drop(&mut self) {
                    // SAFETY: pairs the disable below.
                    unsafe { __rtsan_enable() };
                }
            }
            // SAFETY: every mfdk_rtsan build links RealtimeSanitizer's
            // runtime; the enable runs when `_enable` drops.
            unsafe { __rtsan_disable() };
            let _enable = Enable;
            f()
        }
        #[cfg(not(mfdk_rtsan))]
        f()
    }
}

use std::ops::Range;

use mxl_sys::{Libmxl, mxlRational};

mod clock;
#[cfg(any(test, feature = "harness"))]
mod harness;
pub mod window;

pub use clock::{ClockStatus, Reading, Step, Steps, TAI_UTC_OFFSET_S, sleep_monotonic};
#[cfg(any(test, feature = "harness"))]
pub use harness::Harness;

/// The arming window: a parameter slot is pushed only once the first tick
/// it covers starts within this many nanoseconds, and a followed input's
/// flow is stamped this far past the floor while its lane is unbuilt.
pub const W_ARM_NS: u64 = 1_000_000_000;

/// A rate of indices per second, as a fraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rate {
    numerator: i64,
    denominator: i64,
}

impl Rate {
    /// The rate `numerator / denominator`, or `None` unless both are
    /// positive and the period is at least one nanosecond. libmxl defines
    /// both conversions for every such rate.
    pub const fn new(numerator: i64, denominator: i64) -> Option<Rate> {
        if numerator > 0
            && denominator > 0
            && numerator as i128 <= denominator as i128 * 1_000_000_000
        {
            Some(Rate {
                numerator,
                denominator,
            })
        } else {
            None
        }
    }

    pub const fn numerator(self) -> i64 {
        self.numerator
    }

    pub const fn denominator(self) -> i64 {
        self.denominator
    }

    /// Whether the two fractions are the same rate, such as 50/1 and 100/2.
    pub fn same_as(self, other: Rate) -> bool {
        i128::from(self.numerator) * i128::from(other.denominator)
            == i128::from(other.numerator) * i128::from(self.denominator)
    }

    fn to_mxl(self) -> mxlRational {
        mxlRational {
            numerator: self.numerator,
            denominator: self.denominator,
        }
    }
}

/// Index math: libmxl's two conversions, and the operations composed from
/// them. An implementation provides the two conversions only.
///
/// libmxl computes times as `i64`: times, and the times of indices, are
/// at most `i64::MAX` nanoseconds.
pub trait IndexMath {
    /// The time of `index`, rounded to the nearest nanosecond:
    /// `mxlIndexToTimestamp`.
    fn time_of(&self, rate: Rate, index: u64) -> u64;

    /// The index nearest `time`: `mxlTimestampToIndex`. An index is
    /// returned from half a period before its own time on.
    fn index_at(&self, rate: Rate, time: u64) -> u64;

    /// The first index whose time is at or after `time`.
    fn first_index_from(&self, rate: Rate, time: u64) -> u64 {
        let index = self.index_at(rate, time);
        if self.time_of(rate, index) < time {
            index + 1
        } else {
            index
        }
    }

    /// The indices at rate `to` that start within the time of `indices`
    /// at rate `from`: at or after the time of its first index and before
    /// the time of its end.
    fn range_of(&self, from: Rate, indices: Range<u64>, to: Rate) -> Range<u64> {
        let start = self.first_index_from(to, self.time_of(from, indices.start));
        let end = self.first_index_from(to, self.time_of(from, indices.end));
        start..end
    }
}

/// libmxl's index math and clock.
#[derive(Clone, Copy)]
pub struct Mxl<'a> {
    libmxl: &'a Libmxl,
}

impl<'a> Mxl<'a> {
    pub fn new(libmxl: &'a Libmxl) -> Self {
        Mxl { libmxl }
    }

    /// The time now, from libmxl's clock: `mxlGetTime`, which reads the
    /// kernel's `CLOCK_TAI`. [`ClockStatus`] checks that it does.
    pub fn now(&self) -> u64 {
        // SAFETY: mxlGetTime takes no arguments and only reads a clock.
        unsafe { self.libmxl.mxlGetTime() }
    }

    /// Sleeps until the TAI time `t`: `mxlSleepUntil`.
    pub fn sleep_until(&self, t: u64) {
        // SAFETY: mxlSleepUntil takes a time by value and only sleeps.
        rtsan::allow(|| unsafe { self.libmxl.mxlSleepUntil(t) })
    }
}

impl IndexMath for Mxl<'_> {
    fn time_of(&self, rate: Rate, index: u64) -> u64 {
        let rate = rate.to_mxl();
        // SAFETY: `rate` is a valid mxlRational that outlives the call,
        // which only reads it.
        unsafe { self.libmxl.mxlIndexToTimestamp(&rate, index) }
    }

    fn index_at(&self, rate: Rate, time: u64) -> u64 {
        let rate = rate.to_mxl();
        // SAFETY: as in time_of.
        unsafe { self.libmxl.mxlTimestampToIndex(&rate, time) }
    }
}

/// The longest hold D, in ns.
pub const MAX_HOLD_NS: u64 = 10_000_000;

/// The least hold D of a discrete domain, in ns. A tick is withheld as late
/// when the thread that decides it first looks at it past its hold. Three
/// engines on one host under normal load lose ticks at 1 ms. At 1.5 ms, from
/// 25 to 120 ticks a second, they lose one only where the host itself runs a
/// lane later than that. Half of 1.5 ms on top is the margin.
pub const MIN_HOLD_NS: u64 = 2_250_000;

/// The leader's commit time c in the lead, in ns.
pub const COMMIT_NS: u64 = 4_000_000;

/// The contact window w a set starts with, in ns, where the tick is long
/// enough for it.
pub const WINDOW_NS: u64 = 6_000_000;

/// The longest contact window w of a domain at tick period `tau`, in ns:
/// what [`MIN_HOLD_NS`] leaves of a tick of a discrete domain, video and
/// data. A continuous domain's hold takes nothing from w, so it has none.
pub fn longest_window(tau: u64, continuous: bool) -> u64 {
    match continuous {
        true => u64::MAX,
        false => tau.saturating_sub(MIN_HOLD_NS),
    }
}

/// The contact window w a set at tick period `tau` starts with, in ns:
/// [`WINDOW_NS`], or [`longest_window`] where that is shorter.
pub fn starting_window(tau: u64, continuous: bool) -> u64 {
    WINDOW_NS.min(longest_window(tau, continuous))
}

/// The hold D of a domain at tick period `tau` with contact window `w`, in
/// ns: 10 ms for a continuous domain, audio, and `min(10 ms, tau - w)` for
/// a discrete one, video and data.
pub fn hold(tau: u64, w: u64, continuous: bool) -> u64 {
    if continuous {
        MAX_HOLD_NS
    } else {
        MAX_HOLD_NS.min(tau.saturating_sub(w))
    }
}

#[cfg(test)]
mod tests {
    use super::{Harness, IndexMath, Rate};

    /// Rows of `tests/libmxl-table.txt`, generated from libmxl by
    /// `tests/libmxl.rs`.
    const TABLE: &str = include_str!("../tests/libmxl-table.txt");

    fn rate(text: &str) -> Rate {
        let (numerator, denominator) = text.split_once('/').unwrap();
        Rate::new(numerator.parse().unwrap(), denominator.parse().unwrap()).unwrap()
    }

    #[test]
    fn the_harness_math_equals_the_table_generated_from_libmxl() {
        let mut rows = std::collections::HashMap::new();
        for line in TABLE.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let n = |i: usize| f[i].parse::<u64>().unwrap();
            match f[0] {
                "time_of" => assert_eq!(Harness.time_of(rate(f[1]), n(2)), n(3), "{line}"),
                "index_at" => assert_eq!(Harness.index_at(rate(f[1]), n(2)), n(3), "{line}"),
                "first_index_from" => {
                    assert_eq!(Harness.first_index_from(rate(f[1]), n(2)), n(3), "{line}")
                }
                "range_of" => assert_eq!(
                    Harness.range_of(rate(f[1]), n(2)..n(3), rate(f[4])),
                    n(5)..n(6),
                    "{line}"
                ),
                other => panic!("unknown operation {other} in {line}"),
            }
            *rows.entry(f[0]).or_insert(0) += 1;
        }
        for operation in ["time_of", "index_at", "first_index_from", "range_of"] {
            assert!(rows.get(operation) >= Some(&30), "{rows:?}");
        }
    }

    #[test]
    fn rates_compare_as_fractions() {
        let r = |n, d| Rate::new(n, d).unwrap();
        assert!(r(50, 1).same_as(r(100, 2)));
        assert!(!r(50, 1).same_as(r(25, 1)));
        assert!(!r(60000, 1001).same_as(r(60, 1)));
    }

    #[test]
    fn a_rate_is_positive_with_a_period_of_at_least_one_nanosecond() {
        assert!(Rate::new(50, 1).is_some());
        assert!(Rate::new(1_000_000_000, 1).is_some());
        assert!(Rate::new(1_000_000_001, 1).is_none());
        assert!(Rate::new(0, 1).is_none());
        assert!(Rate::new(25, 0).is_none());
        assert!(Rate::new(-25, -1).is_none());
    }

    // 48 kHz audio at 59.94p video: 800.8 samples a frame, so ranges of
    // five consecutive frames hold 801, 801, 801, 801 and 800 samples in
    // some order, and they tile the sample timeline without a gap.
    #[test]
    fn ranges_at_another_rate_tile_and_follow_the_ratio() {
        let video = Rate::new(60000, 1001).unwrap();
        let audio = Rate::new(48000, 1).unwrap();
        let first = Harness.index_at(video, 1_798_761_600_000_000_000);
        let ranges: Vec<_> = (first..first + 5)
            .map(|i| Harness.range_of(video, i..i + 1, audio))
            .collect();
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        let mut lengths: Vec<u64> = ranges.iter().map(|r| r.end - r.start).collect();
        lengths.sort();
        assert_eq!(lengths, [800, 801, 801, 801, 801]);
    }

    // The nearest index is not the first index at or after a time: from
    // half a period before its own time, libmxl already returns the next
    // index.
    #[test]
    fn the_first_index_from_a_time_is_not_the_nearest() {
        let rate = Rate::new(50, 1).unwrap();
        let time = Harness.time_of(rate, 100) - 5_000_000;
        assert_eq!(Harness.index_at(rate, time), 100);
        assert_eq!(Harness.first_index_from(rate, time), 100);
        let time = Harness.time_of(rate, 100) + 1;
        assert_eq!(Harness.index_at(rate, time), 100);
        assert_eq!(Harness.first_index_from(rate, time), 101);
    }
}
