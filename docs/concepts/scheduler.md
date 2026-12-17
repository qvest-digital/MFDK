# Scheduler and the control-to-RT contract

`mfdk-rt` holds the schedule of a clock domain's ticks, the params feed
from the reducer to the thread that runs `process`, the writer token of
each output, and the wait-free rings both use.

## A tick's instants

Tick k of a domain with block B covers the indices `[kB, (k+1)B)` of its
rate and ends at `T((k+1)B)`, libmxl's time of that index. Every other
instant of the tick is that end plus durations:

| instant | replicated | singleton |
|---|---|---|
| due: inputs are read | end + M | end + M |
| earliest commit | due + K | due + K |
| bound: on time if computed (and fenced) by then | due + K + D | due + K + C + J |
| last instant | bound + w: the withhold is committed | bound + one tick: committed late until then, filled after |

K is `depth - 1` ticks of the period rounded up to a nanosecond; depth
is 1 to 3. The timeline is libmxl's, `i64` nanoseconds. Every duration
is checked against it when the schedule is made, and an instant past it
is `None`.

A wake computes the next tick not yet computed, in index order: none is
skipped and none computed twice. When more ticks are due than the
catch-up budget, one for video and data and two for audio, the domain is
beyond it: a replica resyncs and a singleton resumes per its state
class. A fresh start runs first the first tick due at least the build
lead after now.

Each output publishes its write lateness in its flow's IS-04 tags: W,
`M + K + D + w` for a replica and `M + K + C + J` for a singleton, and E,
`M + K`, the earliest an on-time member commits. Both are built from the
declared floor the schedule is made with: M at its floor, the declared
C, and the declared J or 0. A measured jitter or an adapted margin moves
the instants of the ticks, never W or E, so every replica writes the same
tags, and the tags are not compared when a writer finds its flow exists.

## Threads and rings

```mermaid
flowchart LR
  R["reducer: reduce, derive"] -- "slot (from tick, params)" --> P[(params ring, 256)]
  R -- "cover(tick)" --> H[/covered horizon/]
  P --> T["tick thread or pull thread: process"]
  H --> T
  T -- "replaced params" --> B[(return ring, 256)]
  B --> R
  T -- "claim, release" --> K{{writer token per output}}
  C["clock thread"] -- "claim at the last instant" --> K
```

The reducer pushes a slot for each change of the params, naming the
first tick it covers, only once that tick starts within the arming
window of 1 s; a full ring answers `Busy`. Once every entry with an
apply point at or before a tick's start is reduced, the reducer covers
the tick. The RT side takes tick k's params only once they cover k:
`take` answers `None` until the reducer covered k, and while no slot
starts at or before k, so the first slot starts at or before the first
tick taken. The params it replaces go back on the return ring, which
the reducer drains, so the RT thread never frees. When that ring is
full the RT side leaks them: it forgets the params, so their destructor
never runs and their memory stays allocated until the process exits,
and adds one to a counter the reducer's end reads.

The writer token of an output names a tick and its holder, the thread
that runs `process` or the clock thread. Each claims the tick by
compare-and-swap; the holder releases it to the next tick after its
commit, so one thread at a time uses the libmxl writer.

Every ring is single-producer single-consumer, of fixed capacity,
allocated before the first tick. Push and pop never allocate, lock or
block. The ring indices, the covered horizon, the leak counter and each
writer token sit on 128-byte lines of their own. CI runs the ring,
the params feed and the token under loom on amd64 and arm64:

```sh
RUSTFLAGS="--cfg loom" cargo test -p mfdk-rt --lib --release loom
```

## Priorities

A hard-rt tick thread runs SCHED_FIFO in the band 41 to 49,
rate-monotonic: the domain of rank r, 0 for the shortest period, at
`49 - 2r`, never below 41. Where the kernel refuses SCHED_FIFO the
thread stays SCHED_OTHER and the errno is reported.

## Signal state

`mfdk::Signal<F>` holds a function's signal state, the `self` of its
`process`, built with `Default`. Its `process` calls the entry point
`#[mfdk::function]` emits, `mfdk_process`: non-generic and never
inlined, in the function's crate, so every host runs one compiled
`process`.
