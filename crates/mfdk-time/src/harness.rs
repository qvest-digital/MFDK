//! A copy of libmxl's two conversions, for the offline test harness. It
//! repeats libmxl's integer arithmetic, rounding and casts, so that it
//! returns what libmxl returns. CI compares it with libmxl itself and with
//! a table generated from libmxl. Code that runs against a domain uses
//! [`Mxl`](crate::Mxl) instead.

use crate::{IndexMath, Rate};

/// libmxl's index math without libmxl.
#[derive(Clone, Copy, Debug, Default)]
pub struct Harness;

impl IndexMath for Harness {
    fn time_of(&self, rate: Rate, index: u64) -> u64 {
        let numerator = i128::from(rate.numerator);
        let denominator = i128::from(rate.denominator);
        ((i128::from(index) * denominator * 1_000_000_000 + numerator / 2) / numerator) as i64
            as u64
    }

    fn index_at(&self, rate: Rate, time: u64) -> u64 {
        let numerator = i128::from(rate.numerator);
        let denominator = i128::from(rate.denominator);
        ((i128::from(time as i64) * numerator + 500_000_000 * denominator)
            / (1_000_000_000 * denominator)) as u64
    }
}
