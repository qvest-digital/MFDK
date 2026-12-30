# RT set-up, the denormal mode and the RT gates

A media function starts on nodes and in pods that grant RT to different
degrees. `mfdk_rt::setup` takes what is granted and reports the rest;
`mfdk-preflight` refuses a CPU the build cannot run on; the gates keep
blocking calls off the RT paths and keep content equal across nodes.

## Order

```mermaid
flowchart LR
  PF["mfdk-preflight: CPU baseline"] -- starts --> P["setup::process on the main thread"]
  P --> B["Lane::build, Lane::prefault"]
  B --> L["setup::lock"]
  L --> O["Lane::open_inputs"]
  O --> F["first tick chosen"]
  F --> S["threads spawned"]
  S --> T["setup::thread on each"]
  T --> R["tick, pull, reducer loops"]
```

## Preflight

`mfdk-preflight <program> [args...]` is built for its arch's generic
baseline. It reads the CPU's features from `/proc/cpuinfo` and starts the
program when every feature of the BOM's baseline for the arch is there:
`x86-64-v3` on amd64, `armv8.5-a` on arm64. A missing feature exits 78
and names the features:

```
cpu_baseline: the CPU lacks avx2, fma of x86-64-v3
```

The set, `mfdk_rt::preflight::REQUIRED`, follows the architecture's
definition of the baseline, the x86-64 psABI level or the features Arm
makes mandatory up to the version, so it holds whatever a compiler emits
for it; the check reads those user space can detect. A missing program, and a `/proc/cpuinfo` that cannot be
read, also exit 78.

The preflight stays the program's parent. It is process 1 of the container,
asleep but for signals, and sets no priority, CPU or memory lock, so the
program starts with what the container grants.

```mermaid
flowchart TD
  S["start the program"] --> W["wait"]
  W -- "SIGTERM, SIGINT, SIGHUP" --> F["send it to the program"] --> W
  W -- "the program ended" --> Q{"exit 75, the message starts with rejoin:,<br/>no signal was sent on, no process left behind,<br/>under 10 starts again in 10 min?"}
  Q -- yes --> C["clear the termination message"] --> S
  Q -- no --> E["exit as the program did,<br/>128 + the signal's number for a signal"]
```

So an engine that left to [rejoin its set](replication.md#restart-empty), also
one that stood still past its [catch-up budget](scheduler.md#a-ticks-instants), is
back after the join alone, without the kubelet's restart back-off of up to
5 minutes. Its container does not restart: the preflight writes `starts the
engine again to rejoin, N of at most 10 in 10 min` to stderr, and
[`MfdkReplicaRejoining`](../reference/observability.md#dashboards-and-alerts) counts the
rejoin. The eleventh within 10 minutes ends the container, and the kubelet
backs off as for any other exit. Without a termination log, as outside
Kubernetes, every end is passed on.

## Steps

Each step returns `Active`, `Degraded` or `Off` with the reason, and none
stops the start. `Report::degraded` lists what fell short and
`Report::fifo_held` whether every tick thread runs SCHED_FIFO; the caller
decides what each costs.

`setup::process` runs on the main thread before any other thread starts:

| step | what | degraded when |
|---|---|---|
| `stack` | 512 KiB as the default stack of threads created without a size of their own | the attribute call fails |
| `limits` | raises the binary's permitted CAP_SYS_NICE and CAP_IPC_LOCK to effective when `capabilities` is set; reports the RT priority and memlock limits, and whether the nice limit admits the nice -20 fallback | neither a capability nor the limit admits the priority or the lock |
| `dumpable` | `PR_SET_DUMPABLE` 1, so `/proc/self` stays readable after a capability raise | prctl fails |
| `numa` | `set_mempolicy(MPOL_LOCAL)` | the call fails |
| `cpus` | the CPU plan below | an RT CPU shares its core, the non-RT threads share the RT cores' siblings or the RT CPUs, or there are fewer CPUs than domains |
| `isolation` | the main thread, and every thread it spawns later, on the non-RT set | the plan pinned nothing (`Off`), or `sched_setaffinity` fails |
| `swap` | swap off for the cgroup or the node | swap is on |
| `domain` | the MXL domain on tmpfs, ramfs, hugetlbfs or a file system whose type `Process::memory_fs` lists | it is on another file system; the chart's `mxl.memoryFsTypes` adds a type |

`setup::lock` runs on the main thread once the lane is built and
`Lane::prefault` wrote each page of its own slots and fills, so the lock
holds what the build mapped, and before `Lane::open_inputs`, so it holds
none of the input flows' mappings:

| step | what | degraded when |
|---|---|---|
| `mlock` | `mlockall(MCL_CURRENT)` | neither CAP_IPC_LOCK nor the memlock limit admits it |

`setup::prefault` writes every page a buffer spans once, its last
included, keeping its bytes; a fresh allocation's page is mapped only
when first written. An input flow's mapping is prefaulted, not locked: a
lock would count the upstream's ring into this process's locked memory.
Where an input opens, at `Lane::open_inputs` or later on the opener
thread, its readable history is read once through `Reader::history`,
and its held slot, allocated after the lock, is written and locked by
`setup::prefault_and_lock`, as `Feeder::change` does for a committed
flow's black grain or silence; `Counts::unlocked` counts a lock
refused. The tick thread's first lap over that history then takes no
page fault. libmxl maps a flow's files unpopulated and hands out a slot
only through a read or a write, so the grain slot past the head at the
open, the unread half of each channel ring of an audio input, and each
slot of an output's member flow on its first lap, still fault on the
tick thread.

`setup::thread` runs first on the threads that run `process`, `reduce` or
`derive` and on the pull clock:

| step | what | for |
|---|---|---|
| `denormal` | the denormal mode, read back | threads that run `process`, `reduce` or `derive` |
| `slack` | timer slack 1 ns | every thread |
| `pin` | the thread's CPU from the plan | hard-rt tick threads, when the plan pins |
| `stack lock` | `mlock` of the thread's own stack, a mapping made after `setup::lock`, which maps all of it on the node of the CPU it is pinned to | every thread |
| `fifo` | SCHED_FIFO at the thread's priority (see the scheduler's priorities) | hard-rt tick threads in every mode, pull clock only with `rt.mode: capabilities` |
| `signals` | every signal blocked but SIGSEGV, SIGBUS, SIGILL, SIGFPE and SIGABRT, which a fault raises: the kernel forces a blocked hardware fault to its default action, past the fault record's handler | every thread |

The runtime's [other threads](runtime.md#threads), the contact threads among
them, run at SCHED_OTHER without it.

A refused SCHED_FIFO tells its cause apart: no CAP_SYS_NICE and an RT
priority limit below the priority, or the permission held and the kernel
refusing anyway, reported with the kernel release, the cgroup version and
`cpu.rt_runtime_us`. The thread then runs SCHED_OTHER at nice -20, or
plain SCHED_OTHER where that is refused too.

`setup::counters(tid)` reads a thread's minor and major faults and
voluntary and involuntary switches from `/proc/self/task/<tid>`.

## CPU plan

Pinning is right only on exclusive CPUs, which the static CPU manager
gives a container whose request is a whole number of CPUs equal to its
limit, as its allowed set. The plan pins when there is a hard-rt domain,
`MFDK_CPU_REQUEST` and `MFDK_CPU_LIMIT` (millicores) are equal and a
whole number of CPUs equal to the allowed set's size, and the cgroup's
CPU quota is unlimited or the same; otherwise every thread runs on the
whole allowed set and the step is `Off`. A request without a limit that
matches the allowed set is the shared pool, not exclusive CPUs.

A component supports one clock domain. With one hard-rt domain and
four allowed CPUs, a plan with SMT pairs (0, 2) and (1, 3) gives:

```text
domain rank 0 -> cpu 3   sibling 1 stays idle
non-RT set    -> 0 2
```

The following two-domain example illustrates the scheduler algorithm
only. The [descriptor](../reference/descriptor.md#checks) rejects a
second domain.

```text
allowed 0..7, SMT pairs (c, c+4), two hard-rt domains

domain rank 0 -> cpu 7   sibling 3 stays idle
domain rank 1 -> cpu 6   sibling 2 stays idle
non-RT set    -> 0 1 4 5
```

Each hard-rt domain, by rank, takes the highest CPU whose SMT siblings are
all allowed and unused, and those siblings stay idle. Without such a core
it takes the highest free CPU. Every other thread runs on what is left,
else on the hard-rt CPUs' siblings, else on the whole allowed set. Each of
these fallbacks degrades the step. The report names each RT CPU's NUMA
node.

## The denormal mode

Replicas of one arch produce equal content only when every thread that
computes it treats subnormal floats the same way. `mfdk_rt::fpenv` sets
one mode per thread, chosen at compile time:

| arch | register | bits |
|---|---|---|
| x86_64 | MXCSR | FTZ (15), DAZ (6) |
| aarch64 | FPCR | FZ (24) |

On both arches subnormal inputs read as zero and subnormal results flush
to zero. Tokio worker threads keep the default mode.

The hard-rt and pull hosts read the mode back before and after
`process`. A replicated tick computed without it, or after `process`
changed it, is withheld with reason `Fpenv`; a singleton commits.

## RT gates

- No allocation: `mfdk_rt::gate::Counting` as a test binary's global
  allocator counts the allocations and frees a thread makes inside
  `gate::rt`. The no-allocation tests drive the RT halves of the rings,
  the params feed and the writer token, and a function's `process`.
- RealtimeSanitizer: built on nightly with
  `RUSTFLAGS="-Zsanitizer=realtime --cfg mfdk_rtsan"` and `--target`,
  `gate::rt`, the hard-rt host's loop and the pull host's clock thread
  are nonblocking functions, and a blocking call inside them aborts
  with the call named. `mfdk_time::rtsan::allow` takes these calls out
  of the check, by call site: the clock's sleep on `CLOCK_MONOTONIC`,
  and libmxl's two commits, which wake the flow's readers, and two
  non-blocking reads. CI runs the no-allocation tests so on both
  arches, the hard-rt loop and the clock thread on libmxl among them.
- Deny lists: clippy configurations whose entries carry a lint id.

| id | what fails | where |
|---|---|---|
| MFDK-LNT-001 | a clock, randomness, environment, file or network I/O, a thread, a hash container, a std transcendental, run-time CPU-feature detection, an x86 approximate reciprocal or reciprocal square root | `crates/mfdk-lint/compute/clippy.toml`, for a compute crate |
| MFDK-LNT-002 | a lock, a wait, a sleep, a yield, a lazy initialisation, a flow open or a format call | `crates/mfdk-rt/clippy.toml`, and for a function's library in `mfdk check` |
| MFDK-LNT-003 | a `libm` without `force-soft-floats`, a `num-traits` with `std`, in the release binary's graph outside `mfdk`'s own dependencies | `mfdk_lint::float_math` over `cargo tree -e normal,no-proc-macro --prune mfdk --prefix none --format '{p}\|{f}'` |
| MFDK-LNT-004 | `cfg!`, `#[cfg]`, `#[cfg_attr]`, `cfg_if!` or `cfg_select!` in or on a `describe` of `impl Component`, or a `cfg` on a module around it | `mfdk_lint::describe` over a source file |

Code in `mfdk-rt` that runs off RT, at start or on the opener thread,
allows the LNT-002 lints with the reason. clippy only warns about an
entry whose path does not resolve, so each list has a probe that uses
every entry once, and `.github/scripts/lint_probes.py` fails CI unless
clippy flags each there. An entry that exists on one arch only is checked
on that arch.

`mfdk check`'s rt step holds a function's hard-rt `process` to the
same gates: [RT gates and budget](../reference/check.md#rt-gates-and-budget).
