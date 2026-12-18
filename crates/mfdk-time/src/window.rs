//! Quantiles of timings over a sliding window.
//!
//! A measured requirement, such as the contact window w or the margin M,
//! takes the p99.99 of its samples over the last 300 s: it rises at once
//! when slow samples arrive, and falls only once they are older than the
//! window. [`Window`] keeps one [`Histogram`] per 30 s slot, so a sample
//! leaves it between 270 s and 300 s after it was recorded. A window of
//! samples that come less often than [`MEASURED`] in 270 s keeps them
//! longer ([`Window::keeping`]), or it would never count as measured.

/// p99.99, in parts per million.
pub const P9999: u64 = 999_900;

/// Samples a quantile needs before it counts as measured.
pub const MEASURED: u64 = 10_000;

/// The span of one slot of a [`Window`], in ns.
pub const SLOT: u64 = 30_000_000_000;

/// Slots in a [`Window`]: ten of [`SLOT`], 300 s.
pub const SLOTS: usize = 10;

const BUCKETS: usize = 256;

/// Buckets per doubling of a log-scale [`Histogram`].
const SUB: u64 = 32;

/// Counts of samples in 256 buckets, the last bucket above them all for
/// every larger sample. The buckets are of one width, or of one width up
/// to 64 widths and from there 32 to each doubling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    bucket: u64,
    log: bool,
    buckets: [u64; BUCKETS + 1],
    count: u64,
}

impl Histogram {
    /// An empty histogram of buckets `bucket` ns wide.
    ///
    /// # Panics
    ///
    /// If `bucket` is 0.
    pub fn new(bucket: u64) -> Histogram {
        assert!(bucket > 0, "a bucket has a width");
        Histogram {
            bucket,
            log: false,
            buckets: [0; BUCKETS + 1],
            count: 0,
        }
    }

    /// An empty histogram whose first 64 buckets are `bucket` ns wide and
    /// whose later ones split each doubling into 32: it spans 4096
    /// `bucket`, and a bucket's upper bound lies at most 1/32 above the
    /// samples in it past the first 64.
    ///
    /// # Panics
    ///
    /// If `bucket` is 0.
    ///
    /// ```
    /// use mfdk_time::window::Histogram;
    /// let mut h = Histogram::log(1_000_000);
    /// h.record(29_500_000);
    /// assert_eq!(h.quantile(1_000_000), Some(30_000_000));
    /// h.record(1_000_000_000);
    /// assert_eq!(h.quantile(1_000_000), Some(1_008_000_000));
    /// h.record(4_096_000_000);
    /// assert_eq!(h.quantile(1_000_000), Some(u64::MAX));
    /// ```
    pub fn log(bucket: u64) -> Histogram {
        Histogram {
            log: true,
            ..Histogram::new(bucket)
        }
    }

    fn index(&self, ns: u64) -> usize {
        let b = ns / self.bucket;
        let i = if !self.log || b < 2 * SUB {
            b
        } else {
            // b lies in [SUB 2^k, SUB 2^(k + 1)), split into SUB buckets
            // 2^k wide.
            let k = u64::from(b.ilog2() - SUB.ilog2());
            SUB * k + (b >> k)
        };
        usize::try_from(i).map_or(BUCKETS, |i| i.min(BUCKETS))
    }

    /// The upper bound of bucket `i` below the last, in ns.
    fn upper(&self, i: usize) -> u64 {
        let i = i as u64;
        let b = if !self.log || i < 2 * SUB {
            i + 1
        } else {
            let k = i / SUB - 1;
            (SUB + i % SUB + 1) << k
        };
        b.saturating_mul(self.bucket)
    }

    pub fn record(&mut self, ns: u64) {
        let i = self.index(ns);
        self.buckets[i] = self.buckets[i].saturating_add(1);
        self.count = self.count.saturating_add(1);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// The upper bound of the bucket holding the `ppm` quantile, in ns,
    /// `u64::MAX` in the last bucket, and `None` when empty.
    ///
    /// ```
    /// use mfdk_time::window::{Histogram, P9999};
    /// let mut h = Histogram::new(50_000);
    /// for _ in 0..9_999 {
    ///     h.record(120_000);
    /// }
    /// h.record(3_000_000);
    /// assert_eq!(h.quantile(P9999), Some(150_000));
    /// ```
    pub fn quantile(&self, ppm: u64) -> Option<u64> {
        let rank = u64::try_from(u128::from(self.count) * u128::from(ppm.min(1_000_000)))
            .unwrap_or(u64::MAX)
            .div_ceil(1_000_000)
            .max(1);
        let mut seen = 0u64;
        for (i, n) in self.buckets.iter().enumerate() {
            seen = seen.saturating_add(*n);
            if seen >= rank {
                return Some(if i == BUCKETS {
                    u64::MAX
                } else {
                    self.upper(i)
                });
            }
        }
        None
    }

    fn subtract(&mut self, other: &Histogram) {
        for (a, b) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *a = a.saturating_sub(*b);
        }
        self.count = self.count.saturating_sub(other.count);
    }

    fn clear(&mut self) {
        self.buckets = [0; BUCKETS + 1];
        self.count = 0;
    }
}

/// A [`Histogram`] of the samples recorded in the last [`SLOTS`] slots of
/// [`SLOT`], or of the longer span [`Window::keeping`] sets. Time is the
/// owner's clock in ns; it does not allocate.
#[derive(Clone, Debug)]
pub struct Window {
    slots: [Histogram; SLOTS],
    total: Histogram,
    /// The span of each slot, in ns.
    slot: u64,
    /// The slot samples go to now, and the start of its span.
    current: usize,
    start: u64,
}

impl Window {
    /// An empty window of buckets `bucket` ns wide, its first slot
    /// starting at `now`.
    pub fn new(bucket: u64, now: u64) -> Window {
        Window::of(Histogram::new(bucket), now)
    }

    /// An empty window of histograms like `empty`, which holds no sample,
    /// its first slot starting at `now`.
    pub fn of(empty: Histogram, now: u64) -> Window {
        Window::keeping(empty, now, 0)
    }

    /// As [`Window::of`], a window that also keeps each sample for at
    /// least `keep` ns: its slots are [`SLOT`] long, or longer where
    /// [`SLOTS`] - 1 of them would span less than `keep`. A sample leaves
    /// it between `SLOTS - 1` and `SLOTS` slots after it was recorded.
    pub fn keeping(empty: Histogram, now: u64, keep: u64) -> Window {
        Window {
            slots: std::array::from_fn(|_| empty.clone()),
            total: empty,
            slot: SLOT.max(keep.div_ceil(SLOTS as u64 - 1)),
            current: 0,
            start: now,
        }
    }

    /// Moves the window to `now`: every slot whose span ended more than
    /// the window ago is emptied. A `now` before the current slot changes
    /// nothing.
    pub fn advance(&mut self, now: u64) {
        let mut moves = now.saturating_sub(self.start) / self.slot;
        if moves >= SLOTS as u64 {
            for s in &mut self.slots {
                s.clear();
            }
            self.total.clear();
            self.start = self.start.saturating_add(moves.saturating_mul(self.slot));
            return;
        }
        while moves > 0 {
            self.current = (self.current + 1) % SLOTS;
            let old = &mut self.slots[self.current];
            self.total.subtract(old);
            old.clear();
            self.start = self.start.saturating_add(self.slot);
            moves -= 1;
        }
    }

    pub fn record(&mut self, ns: u64, now: u64) {
        self.advance(now);
        self.slots[self.current].record(ns);
        self.total.record(ns);
    }

    /// The samples of the window as of the last [`Window::advance`] or
    /// [`Window::record`].
    pub fn total(&self) -> &Histogram {
        &self.total
    }

    /// The p99.99 of the window once it holds [`MEASURED`] samples.
    pub fn p9999(&self) -> Option<u64> {
        (self.total.count() >= MEASURED)
            .then(|| self.total.quantile(P9999))
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: u64 = 1_000;
    const S: u64 = 1_000_000_000;

    #[test]
    fn a_histogram_quantile_is_its_bucket_bound() {
        let mut h = Histogram::new(50 * US);
        assert_eq!(h.quantile(P9999), None);
        for _ in 0..10_000 {
            h.record(120 * US);
        }
        assert_eq!(h.quantile(P9999), Some(150 * US));
        h.record(20_000 * US);
        assert_eq!(h.quantile(1_000_000), Some(u64::MAX));
        assert_eq!(h.quantile(P9999), Some(150 * US));
    }

    // A spike raises the requirement at once and leaves it only once it is
    // older than the window: before the window it stays.
    #[test]
    fn a_spike_raises_at_once_and_ages_out_with_its_slot() {
        let mut w = Window::new(50 * US, 0);
        for i in 0..20_000u64 {
            w.record(100 * US, i * 1_000_000);
        }
        assert_eq!(w.p9999(), Some(150 * US));
        let spike = 20 * S;
        // More than one in 10^4 of every sample the window will hold.
        for _ in 0..50 {
            w.record(5_000 * US, spike);
        }
        assert_eq!(w.p9999(), Some(5_050 * US));
        // Steady samples go on for 260 s more: the spike's slot is still in
        // the window.
        let mut now = spike;
        while now < spike + 260 * S {
            now += 2_000_000;
            w.record(100 * US, now);
        }
        assert_eq!(w.p9999(), Some(5_050 * US));
        while now < spike + 300 * S {
            now += 2_000_000;
            w.record(100 * US, now);
        }
        assert_eq!(w.p9999(), Some(150 * US));
    }

    // Linear to 64 buckets, then 32 to each doubling: every sample lies in
    // a bucket whose upper bound is above it by at most a bucket or 1/32.
    #[test]
    fn a_log_histogram_bounds_each_sample_within_one_32nd() {
        let ms = 1_000_000;
        for ns in (0..4096 * ms).step_by(77_777) {
            let mut h = Histogram::log(ms);
            h.record(ns);
            let upper = h.quantile(1_000_000).unwrap();
            assert!(upper > ns, "{ns}");
            assert!(upper - ns <= ms.max(ns / 32), "{ns}: {upper}");
        }
        let mut h = Histogram::log(ms);
        h.record(64 * ms);
        assert_eq!(h.quantile(1_000_000), Some(66 * ms));
        h.record(4096 * ms);
        assert_eq!(h.quantile(1_000_000), Some(u64::MAX));
    }

    #[test]
    fn a_window_counts_as_measured_from_ten_thousand_samples() {
        let mut w = Window::new(50 * US, 0);
        for i in 0..MEASURED - 1 {
            w.record(100 * US, i);
        }
        assert_eq!(w.p9999(), None);
        w.record(100 * US, MEASURED);
        assert_eq!(w.p9999(), Some(150 * US));
    }

    // A 25p input arrives 25 times a second, 6750 times in the 270 s a
    // window of 30 s slots surely keeps: kept for as long as 10^4 of its
    // arrivals take, its window counts as measured from the 10^4th on, at
    // every arrival.
    #[test]
    fn a_window_keeping_ten_thousand_25p_arrivals_stays_measured() {
        let period = 40_000_000;
        let mut kept = Window::keeping(Histogram::log(1_000_000), 0, MEASURED * period);
        let mut default = Window::of(Histogram::log(1_000_000), 0);
        for i in 0..30_000 {
            kept.record(1_000_000, i * period);
            default.record(1_000_000, i * period);
            assert_eq!(kept.p9999().is_some(), i + 1 >= MEASURED, "arrival {i}");
            assert_eq!(default.p9999(), None);
        }
    }

    #[test]
    fn a_window_left_idle_past_its_span_is_empty() {
        let mut w = Window::new(50 * US, 0);
        for i in 0..MEASURED {
            w.record(100 * US, i);
        }
        w.advance(301 * S);
        assert_eq!(w.total().count(), 0);
        w.advance(u64::MAX);
        assert_eq!(w.total().count(), 0);
    }
}
