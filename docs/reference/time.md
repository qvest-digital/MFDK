# Time

`mfdk-time` holds the index and time math of the MXL timeline and reads
the clock it runs on.

## Indices and times

An index at a rate counts periods of that rate from the SMPTE ST 2059
epoch. A time is TAI nanoseconds since that epoch. A `Rate` is a fraction
with a positive numerator and denominator and a period of at least one
nanosecond.

libmxl's two conversions are the only index math, so every process on a
domain places an index at the same time. Every other operation is
composed from them:

| operation | defined as |
|---|---|
| `time_of(rate, i)` | `mxlIndexToTimestamp`: `(i * den * 1e9 + num / 2) / num`, the nearest nanosecond |
| `index_at(rate, t)` | `mxlTimestampToIndex`: `(t * num + 5e8 * den) / (1e9 * den)`, the nearest index |
| `first_index_from(rate, t)` | `i = index_at(rate, t)`, then `i + 1` if `time_of(rate, i) < t`, else `i` |
| `range_of(from, [a, b), to)` | `[first_index_from(to, time_of(from, a)), first_index_from(to, time_of(from, b)))` |

`index_at` rounds to the nearest index, so it returns index N from half
a period before N's own time on. The first index at or after a time is
`first_index_from`, not `index_at`:

```
          time_of(N-1)        time_of(N)          time_of(N+1)
time  --------|---------+---------|---------+---------|-------->
index_at      N-1       |    N    |    N    |   N+1
first_index_from   N    |    N    |   N+1   |   N+1
```

`range_of` finds the indices at one rate that fall within indices at
another. At 60000/1001 a frame holds 800.8 samples of 48000/1, so the
ranges of consecutive frames hold 800 or 801 samples and tile the sample
timeline.

The trait `IndexMath` takes the two conversions and provides the
composed operations. `Mxl` implements the conversions by calling libmxl,
loaded through `mxl-sys`. libmxl computes times as `i64`, so times and
the times of indices are at most `i64::MAX` nanoseconds.

## The harness copy

The `harness` feature adds `Harness`, a copy of the two conversions in
Rust for the offline test harness, which runs without libmxl. It repeats
libmxl's integer arithmetic, rounding and casts. Code that runs against
a domain uses `Mxl`. Two tests keep the copy equal to libmxl:

```mermaid
flowchart LR
  libmxl[libmxl of the domain runtime] -- generates --> table[tests/libmxl-table.txt]
  table -- "unit test, every CI cell" --> harness[Harness]
  libmxl -- "integration test: regenerated and compared" --> table
  libmxl -- "integration test: random rates, times and indices" --> harness
```

The table holds, at 25/1, 50/1, 60000/1001 and 48000/1:

- `time_of` at indices 0 to 2 and at six indices of the current epoch;
- `index_at` and `first_index_from` at times 0 and 1, at each of those
  indices' times and one nanosecond either side, and at the first time
  `index_at` returns each index and one nanosecond before it;
- `range_of` from each rate to each other rate over five ticks, audio at
  blocks of 48 and 256 samples.

Its `first_index_from` values come from the definition, the smallest
index whose time is not before the given time, found with libmxl's
`time_of`. To regenerate the table, run the integration test with
`MFDK_TIME_TABLE` naming the file, then run it again, since the test
compares against the table it was built with. `MFDK_DOMAIN_RUNTIME`
names the domain runtime's prefix, the tree that
[Install](../guides/install.md#3-build-the-domain-runtime) step 3
builds:

```sh
MFDK_DOMAIN_RUNTIME=$PWD/target/domain-runtime/opt/mxl \
MFDK_TIME_TABLE=$PWD/crates/mfdk-time/tests/libmxl-table.txt \
  cargo test -p mfdk-time --test libmxl -- --ignored the_table_is_libmxl_s
```

The filter runs the table's test alone, and each run ends with:

```text
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out
```

While libmxl's math is unchanged, so is the table. The file's clock
tests fail where the kernel holds no TAI offset, and setting one takes
root: [Tests](#tests).

## The clock

`Mxl::now` reads libmxl's clock, `mxlGetTime`. On Linux libmxl reads
`CLOCK_TAI`, which is `CLOCK_REALTIME` plus the kernel's TAI offset,
TAI - UTC in whole seconds. The kernel holds that offset only where a
time daemon sets it and holds 0 otherwise. Built where `CLOCK_TAI` is not
defined, libmxl adds a fixed 37 s to `CLOCK_REALTIME` instead. TAI - UTC
has been 37 s since 2017 (`TAI_UTC_OFFSET_S`).

`ClockStatus::read` reports two offsets and checks them. Neither check
refuses anything.

| field | value |
|---|---|
| `kernel_tai_offset_s` | the kernel's TAI offset, read with `adjtimex` |
| `clock_offset_s` | libmxl's clock minus `CLOCK_REALTIME`, rounded to whole seconds |

| check | true when | false means |
|---|---|---|
| `clock_is_tai()` | `clock_offset_s` equals `kernel_tai_offset_s` | libmxl's clock is not the kernel's `CLOCK_TAI` |
| `offset_is_current()` | `kernel_tai_offset_s` is 37 | the node places every index whole seconds away from a node at 37: 1850 frames at 50p |

`Reading::read` brackets one read of libmxl's clock between two reads of
`CLOCK_MONOTONIC_RAW`. `Reading::moved` gives the most TAI can have moved
against the monotonic clock between two readings. `Steps::wake` reports a step when TAI moved against
the monotonic clock between two readings by more than an allowance plus
the wider bracket; a slow read widens the bracket and is no step.

## Windows

`window::Window` keeps a histogram per 30 s slot over the last 300 s, so
a sample stops counting once it is older; `Window::keeping` lengthens
the slots so that each sample counts for at least a given time. `p9999`
answers once the window holds 10 000 samples, with the upper bound of
the bucket the p99.99 falls in. `Histogram::log` keeps its first 64
buckets of one width and splits each doubling past them into 32: it
spans 4096 widths, and a bucket's bound lies at most 1/32 above the
samples in it.

## Tests

Unit tests run in every CI cell without libmxl: `Harness` against the
table, rate validation, ranges at another rate, rounding a clock
difference to whole seconds, and both checks.

The integration tests in `tests/libmxl.rs` need a domain runtime and are
ignored unless run with `--ignored` and `MFDK_DOMAIN_RUNTIME` set. CI
runs them in the `domain-runtime` job on both arches. They regenerate the
table, compare `Harness` and the composed operations with libmxl, check
that libmxl's clock lies between two `CLOCK_TAI` reads, and check that
`ClockStatus` reports the kernel's offset, `CLOCK_TAI` minus
`CLOCK_REALTIME`. At a kernel TAI offset of 0 the two clocks are equal
and the clock tests fail, so CI sets the runner kernel's offset to 37
first.
