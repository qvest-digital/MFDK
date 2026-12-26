//! Compares the index math and clock with the libmxl of a domain runtime
//! built from `domain-runtime/`. The tests need one, so they are ignored
//! unless run with `--ignored` and `MFDK_DOMAIN_RUNTIME` set to the
//! runtime's prefix (`.../opt/mxl`).
//!
//! `the_table_is_libmxl_s` regenerates `libmxl-table.txt`; with
//! `MFDK_TIME_TABLE` set to a path it also writes the table there.

use std::fmt::Write;
use std::path::PathBuf;
use std::{env, fs};

use mfdk_time::{ClockStatus, Harness, IndexMath, Mxl, Rate};
use mxl_sys::Libmxl;

/// 25p, 50p and 59.94p video, and 48 kHz audio.
const RATES: [(i64, i64); 4] = [(25, 1), (50, 1), (60000, 1001), (48000, 1)];
/// Audio blocks: 1 ms and 256 samples.
const AUDIO_BLOCKS: [u64; 2] = [48, 256];
/// A time of the current epoch's magnitude, 2027-01-01 in TAI ns.
const NOW: u64 = 1_798_761_600_000_000_000;
const TABLE: &str = include_str!("libmxl-table.txt");

fn libmxl() -> Libmxl {
    let prefix = PathBuf::from(
        env::var_os("MFDK_DOMAIN_RUNTIME").expect("MFDK_DOMAIN_RUNTIME names the runtime's prefix"),
    );
    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    unsafe { Libmxl::new(prefix.join("lib/libmxl.so.1")) }.expect("libmxl loads")
}

fn rate((numerator, denominator): (i64, i64)) -> Rate {
    Rate::new(numerator, denominator).unwrap()
}

/// The first index at or after `time` by its definition, the smallest
/// index whose time is not before `time`, searched with libmxl's time_of.
fn first_index_from(mxl: &Mxl, rate: Rate, time: u64) -> u64 {
    let mut index = mxl.index_at(rate, time).saturating_sub(2);
    assert!(index == 0 || mxl.time_of(rate, index) < time);
    while mxl.time_of(rate, index) < time {
        index += 1;
    }
    index
}

/// The first time libmxl's index_at returns `index` (> 0) for.
fn first_time_at(mxl: &Mxl, rate: Rate, index: u64) -> u64 {
    let (mut low, mut high) = (mxl.time_of(rate, index - 1), mxl.time_of(rate, index));
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if mxl.index_at(rate, middle) >= index {
            high = middle;
        } else {
            low = middle;
        }
    }
    high
}

fn ranges(mxl: &Mxl, from: (i64, i64), block: u64) -> impl Iterator<Item = (u64, u64)> {
    let first = mxl.index_at(rate(from), NOW) / block;
    (first..first + 5).map(move |k| (k * block, (k + 1) * block))
}

/// libmxl's conversions at probe times and indices of every rate, and the
/// derived operations by their definition.
fn table(mxl: &Mxl) -> String {
    let mut out = String::from(
        "# Generated from libmxl by tests/libmxl.rs; regenerate, never edit.\n\
         # time_of RATE INDEX TIME\n\
         # index_at RATE TIME INDEX\n\
         # first_index_from RATE TIME INDEX\n\
         # range_of RATE START END RATE START END\n",
    );
    for numbers in RATES {
        let (r, name) = (rate(numbers), format!("{}/{}", numbers.0, numbers.1));
        let now = mxl.index_at(r, NOW);
        let mut times = vec![0, 1];
        for index in [0, 1, 2].into_iter().chain(now..now + 6) {
            let time = mxl.time_of(r, index);
            writeln!(out, "time_of {name} {index} {time}").unwrap();
            times.extend([time.saturating_sub(1), time, time + 1]);
            if index > 0 {
                let first = first_time_at(mxl, r, index);
                times.extend([first - 1, first]);
            }
        }
        times.sort();
        times.dedup();
        for time in &times {
            let index = mxl.index_at(r, *time);
            writeln!(out, "index_at {name} {time} {index}").unwrap();
        }
        for time in &times {
            let index = first_index_from(mxl, r, *time);
            writeln!(out, "first_index_from {name} {time} {index}").unwrap();
        }
    }
    for from in RATES {
        let blocks: &[u64] = if from == (48000, 1) {
            &AUDIO_BLOCKS
        } else {
            &[1]
        };
        for to in RATES.into_iter().filter(|to| *to != from) {
            for (start, end) in blocks.iter().flat_map(|b| ranges(mxl, from, *b)) {
                let time = |index| mxl.time_of(rate(from), index);
                let first = first_index_from(mxl, rate(to), time(start));
                let last = first_index_from(mxl, rate(to), time(end));
                writeln!(
                    out,
                    "range_of {}/{} {start} {end} {}/{} {first} {last}",
                    from.0, from.1, to.0, to.1
                )
                .unwrap();
            }
        }
    }
    out
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_table_is_libmxl_s() {
    let libmxl = libmxl();
    let generated = table(&Mxl::new(&libmxl));
    if let Some(path) = env::var_os("MFDK_TIME_TABLE") {
        fs::write(&path, &generated).unwrap();
    }
    if let Some((line, (want, got))) = generated
        .lines()
        .zip(TABLE.lines())
        .enumerate()
        .find(|(_, (want, got))| want != got)
    {
        panic!(
            "libmxl-table.txt line {}: libmxl gives {want:?}, the table {got:?}; \
             regenerate it with MFDK_TIME_TABLE",
            line + 1
        );
    }
    assert_eq!(generated.lines().count(), TABLE.lines().count());
}

/// A xorshift generator, so a failure names a reproducible case.
struct Probe(u64);

impl Probe {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_harness_math_equals_libmxl_s() {
    let libmxl = libmxl();
    let mxl = Mxl::new(&libmxl);
    let mut probe = Probe(0x9e37_79b9_7f4a_7c15);
    // The rates of the table, then random ones at whole and NTSC
    // denominators.
    let mut rates: Vec<Rate> = RATES.into_iter().map(rate).collect();
    for _ in 0..64 {
        let numerator = 1 + probe.below(200_000) as i64;
        let denominator = [1, 1001][probe.below(2) as usize];
        rates.push(Rate::new(numerator, denominator).unwrap());
    }
    for r in rates {
        // The last index whose time libmxl can represent, and its time.
        let last_index = mxl.index_at(r, i64::MAX as u64) - 1;
        let last_time = mxl.time_of(r, last_index);
        let period = mxl.time_of(r, 1);
        for i in 0..10_000 {
            // Half near the current epoch, half anywhere in libmxl's range.
            let time = if i % 2 == 0 {
                NOW + probe.below(1000 * period)
            } else {
                probe.below(last_time)
            };
            let index = probe.below(last_index);
            assert_eq!(
                Harness.time_of(r, index),
                mxl.time_of(r, index),
                "{r:?} {index}"
            );
            assert_eq!(
                Harness.index_at(r, time),
                mxl.index_at(r, time),
                "{r:?} {time}"
            );
            let first = first_index_from(&mxl, r, time);
            assert_eq!(mxl.first_index_from(r, time), first, "{r:?} {time}");
            assert_eq!(Harness.first_index_from(r, time), first, "{r:?} {time}");
        }
    }
}

fn clock_ns(clock: libc::clockid_t) -> i128 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is valid and writable for the call.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut now) }, 0);
    i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec)
}

/// CLOCK_TAI - CLOCK_REALTIME in whole seconds. At 0 the two clocks are
/// equal and a test cannot tell them apart, so it fails instead.
fn kernel_tai_offset_s() -> i128 {
    let realtime = clock_ns(libc::CLOCK_REALTIME);
    let tai = clock_ns(libc::CLOCK_TAI);
    let offset = (tai - realtime + 500_000_000).div_euclid(1_000_000_000);
    assert_ne!(
        offset, 0,
        "the kernel holds no TAI offset, so CLOCK_TAI equals CLOCK_REALTIME; set one"
    );
    offset
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn libmxl_s_clock_is_clock_tai() {
    let libmxl = libmxl();
    let mxl = Mxl::new(&libmxl);
    kernel_tai_offset_s();
    let before = clock_ns(libc::CLOCK_TAI);
    let now = i128::from(mxl.now());
    let after = clock_ns(libc::CLOCK_TAI);
    assert!(before <= now && now <= after, "{before} {now} {after}");
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_status_carries_the_kernel_tai_offset() {
    let libmxl = libmxl();
    let status = ClockStatus::read(&Mxl::new(&libmxl)).expect("adjtimex reads the clock state");
    println!("{status:?}");
    assert_eq!(
        i128::from(status.kernel_tai_offset_s),
        kernel_tai_offset_s(),
        "{status:?}"
    );
    // libmxl reads the kernel's CLOCK_TAI.
    assert_eq!(
        status.clock_offset_s,
        i64::from(status.kernel_tai_offset_s),
        "{status:?}"
    );
}
