# The runtime process

`mfdk-runtime` is the process a function runs in. A function's `main`
calls `mfdk::run::<F>()` for a hard-rt domain, whose tick thread the
runtime owns, or `mfdk::run_pull::<F, _>(body)` for a soft-rt pull
domain, whose loop `body` is. Both run golden mode when the first
argument is `--mfdk-golden`. This version runs the singleton profile of
a component, its inputs, outputs and families.

```text
main thread                         other threads
  --mfdk-describe: print, exit 0
  block SIGTERM, SIGINT, SIGHUP
  start checks             exit 78
  RT process set-up
  rt.strict: a degraded step exit 78
  open the MXL domain      exit 75
  collect its stale flows, build the lane: the member flows exist
  prefault the lane, lock memory
  rt.strict: a degraded lock exit 78
  open the inputs, their history mapped
                                    opener thread
                                    tick thread: process every tick
                                    or pull thread: body(pull, signal)
  wait for a signal or the lane's end; keep readiness
  SIGTERM: not ready, stop the lane   the thread ends, the opener stops
                                      release the writers: the member
                                      flows go
  exit 0, or the lane's exit code
```

## Arguments

`<binary> --mfdk-describe` prints the descriptor the binary links, in
its canonical bytes, and exits 0. It reads no environment and loads no
libmxl.

## Start checks

Each check refuses the start with exit 78 and names its cause:

| check | refused when |
|---|---|
| `MFDK_DESCRIPTOR_DIGEST` | unset, or not the digest of the linked descriptor |
| `MFDK_CHART_CONTRACT` | unset, or not this binary's MFDK version |
| the lock | not the lock of the linked descriptor |
| `MFDK_MODE` | unset, other than `1`, or the profile offers no singleton |
| `parameters.json` | not JSON, or its values, the mode keys left out, do not decode to the function's parameters |
| `io.json` | an entry that is not an MXL port, a port no port or family of its direction declares, a literal port or a family member booked other than once, an input family's members outside its cardinality |
| `plan` | refuses the booking, its family members included |
| the domain | not one domain, or its execution is not the entry point's |

The runtime reads `parameters.json` and `io.json` from `MFDK_CONFIG`,
the MXL domain from `MFDK_MXL_DOMAIN` and the lock from `MFDK_LOCK`. The
defaults are where the chart and the image put them:
`/etc/mfdk/config`, `/run/mxl` and `/opt/mfdk/share/mfdk/lock.json`.

## The lane

The domain's rate and block come from the descriptor, a parameter taken
at the booking's value. A singleton's schedule has the margin below,
hold 0, window 0 and J 0. C is the declared `computeUs`, which holds at the
largest block, scaled to the booked block B and rounded up: `C(B) =
computeUs x B / B_max`, with `B_max` the top of the block parameter's
range, or the literal block. The bound and the withhold of each tick,
and the W the output flows publish, follow from it. Each output writes
the flow id `io.json` gives its port, its geometry resolved from the
booking's config, labelled `<function> <port>` with the group hint
`<function>:<port>`. The params are `derive` of the default state and
the booking's config, covering every tick from the first, which is due
at least 50 ms after the start.

Each booked input reads the flow id `io.json` gives its port, a family
member as its family declares: the kind, the initial content offset,
the default fill, and the caps, static or from `plan`, whose frame is
the input's frame cap and whose channels its silence's. A silence fill
without a channel count refuses the start. A video, data or event input
reads at the domain's rate. An audio input reads at its flow's sample
rate, which the lane reads from the flow each time it opens it, at start
or when the flow appears or is created again, so a 48 kHz input on a
50/1 domain reads 960 samples a tick. A rate at which a tick can hold no
sample is refused. The opener sizes the input's silence for the rate,
and the silence of an input that never opened a flow has no samples. An
open the opener refuses is logged once per input and cause, as
`mfdk: input <port>: its flow is not opened: <field> is <found>,
expected <expected>`, and the input stays filled. A constant fill, of
an input or an output, is the content `Component::constant` gives the
port at start, one grain of its flow. The lane checks that an input's
constant is not empty; it does not check it against the input's flow.
Each member of an output family writes its own flow, labelled by its
member name.

A singleton's margin M is the largest of its inputs' floors, each less
the input's content offset in input periods, a period being one index
at the input's rate: `floorMs` where declared, else under `auto` two
input periods and at least 12 ms. Without inputs M is 0. M at start
counts an audio input at the rate of its flow there then, and one whose
flow is absent not at all. Each open of an audio input computes the
input's floor at its flow's rate off the tick thread, and the lane
raises M to it, never lowers it, from the tick after the open on,
logged as `mfdk: input <port>: margin <us> us at its flow's rate`. The
outputs' W stays at the M of the start. The singleton does not measure
its inputs' arrival or raise M from it, so an input that arrives later
than M is filled on every tick. An output that follows an input's geometry is refused.

## Threads

| thread | class |
|---|---|
| hard-rt tick | SCHED_FIFO where granted, on its own CPU where the CPU plan pins |
| pull loop | SCHED_OTHER |
| pull clock | SCHED_FIFO at the band's lowest priority where `rt.mode` is `capabilities`, else SCHED_OTHER |

These three block every signal but SIGSEGV, SIGBUS, SIGILL, SIGFPE and
SIGABRT, which a fault raises on them. The main thread and the opener
block SIGTERM, SIGINT and SIGHUP only.

The signal state, the `self` of `process`, is built with `Default` on
the main thread before the RT process set-up.

## RT set-up

The process steps run before the MXL domain is opened. Once the lane is
built, its slots and fills are prefaulted and then the memory is locked,
so the lock holds what the build mapped. The inputs open after the
lock, which holds none of their flows' mappings; each input's readable
history is mapped as it opens. Each thread locks its own stack.
`docs/concepts/rt-setup.md` lists the steps.

| descriptor | effect |
|---|---|
| `rt.strict: true` | a degraded step of the process or of a thread refuses the start, exit 78, naming each such step |
| `rt.require: fifo` | the process is not ready while a thread that asked for SCHED_FIFO runs without it |

`Describe::rt_strict` and `Describe::rt_require_fifo` declare them.

The domain step counts the MXL domain as held in memory on tmpfs, ramfs
or hugetlbfs, and on the file system types `MFDK_MEMORY_FS` lists, in
decimal and comma separated, as `statfs` gives them in `f_type`. The
chart renders it from the value `mxl.memoryFsTypes`; a value that is not
such a list exits 78.

## Readiness

A singleton is ready while the tick after its newest written one has not
passed its last instant, past which the lane writes its fill, and under
`rt.require: fifo` only while every thread that asked for SCHED_FIFO
runs it. A tick counts as written once it was computed or filled and
every output's write of it succeeded. The process writes `mfdk: ready` and
`mfdk: not ready` to stderr as it changes, and is not ready from a
SIGTERM on. It also writes a line for the first failed write of a run of
them and for ticks a singleton beyond its catch-up budget did not
compute.

## SIGTERM

The main thread waits for SIGTERM, SIGINT and SIGHUP, which every other
thread has blocked. On one it turns unready and stops the lane: the
hard-rt loop returns at its next wake, and the pull thread's next
`next_tick` returns `Stop::Stopped`. Ticks computed and not committed
are not written. Once the thread has ended, the writers are released and
libmxl deletes the member flows. If the thread has not ended or the
writers are not released `T_drain`, 20 s, after the signal, the process
ends at once with `_exit(0)`, running no exit handlers, and a
termination message naming the step; its flows stay until a later start
collects them.

## Exit codes

| code | cause |
|---|---|
| 0 | a signal drained, or the pull loop returned `Ok` |
| 1 | unexpected: `process` panicked, libmxl did not load, the timeline ended |
| 70 | a second writer of a flow within the process |
| 73 | `foreign_writer`: another process committed to an output's flow, found by the tick thread or, after the pull loop returned, by the clock thread |
| 75 | the MXL domain cannot be opened at start |
| 78 | a start check refused the booking, the lane cannot be built for it, or `rt.strict` met a degraded set-up step |

The message of every exit but a clean one goes to stderr and to
`/dev/termination-log`, which Kubernetes shows as the container's last
termination reason.
