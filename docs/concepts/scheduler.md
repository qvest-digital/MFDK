# Scheduler and the control-to-RT contract

`mfdk-rt` holds the schedule of a clock domain's ticks, the params feed
from the reducer to the thread that runs `process`, the writer token of
each output, the wait-free rings both use, and the two hosts that run a
domain's ticks.

## A tick's instants

Tick k of a domain with block B covers the indices `[kB, (k+1)B)` of its
rate and ends at `T((k+1)B)`, libmxl's time of that index. Every other
instant of the tick is that end plus durations:

| symbol | duration |
|---|---|
| tau | the tick's period |
| M | the margin: how long after the tick's end its inputs are read ([Timing](verification.md#timing)) |
| K | `depth - 1` ticks, the period rounded up to a nanosecond; depth is 1 or 2 |
| D | the hold: how long after its earliest commit a replicated tick may take to be fenced; 0 for a singleton |
| w | the contact window after D, in which the peers' evidence can still commit the tick; 0 for a singleton |
| C | the declared compute time, `computeUs`, at the configured block |
| J | the wake jitter; the runtime takes 0 |
| X | the write-ahead of [Writing ahead](#writing-ahead), 0 for a replica |

| instant | replicated | singleton |
|---|---|---|
| due: inputs are read | end + M | end + M - X |
| earliest commit | due + K | due + K |
| bound: on time if computed (and fenced) by then | due + K + D | due + K + C + J |
| last instant | bound + w: the withhold is committed | bound + one tick: committed late until then, filled after |

The timeline is libmxl's, `i64` nanoseconds. Every duration
is checked against it when the schedule is made, and an instant past it
is `None`.

Normally a wake computes due ticks once each in index order. The
catch-up budget is one tick for video and data or two for audio,
raised to at least `ceil(10 ms / tau)` ticks. Beyond this budget a
replica stops, to [rejoin](replication.md#restart-empty), and a
singleton goes on at the newest tick. Its signal state is not reset: it
is that of the last tick computed, so a function that needs every tick
looks for a jump in the tick number.
The singleton skips computation for missed ticks. Each output's fill
covers them, the newest the pending queue takes on the hard-rt host and
every one the clock thread withholds on the pull host.

A lane starts at the first tick due at least the build lead, 50 ms, from
now and starting no earlier than the build point, if any. The process
chooses it once the lane is built, its memory locked and its inputs
open, so a slow set-up delays the start and uses up no catch-up budget.
The black grain of each input that fills with black is rendered before
that too, and that of a flow the input changes to before the engine
reports the flow: rendering one takes milliseconds.
The build point is P of
[Geometry from an input](runtime.md#geometry-from-an-input). A replica checks
each candidate at the margin its contact core applies at the tick's
start. A raise learned too late cannot move the first tick back.

Each output publishes its write lateness in its member flow's
definition: W, `M + K + D + w` for a replica and `M + K + C + J - X` for
a singleton, and E, `M + K - X`, the earliest an on-time member commits.
The E of [Stamping](commands.md#stamping) is another: a processed end.
Both are built from the declared floor the schedule is made with: M at
its floor, the declared C, and the declared J or 0. The definition is
written once, so the W it carries is that starting W plus the instance's
raise allowance Y (`timing.raiseMs`), which stays true for the instance's
life. A raise of the timing in force enters only as far as W stays
within it: a replica's leader raises w first, then M, and a singleton's
margin rises at most Y past its floor. The rest is refused and counted
in `mfdk_replica_raise_refused_total{field="margin_ceiling"}`;
`mfdk_replica_raise_capped` is 1 while the requirement exceeds the
allowance or fails a [compute or guard
check](runtime.md#compute-and-guard-checks). A singleton's stays 1 until it
restarts. The set runs on at the
values in force, and an input that arrives later than they allow fills. The tags are not compared when a
writer finds its flow exists.

## Writing ahead

A singleton whose domain declares `ahead: {maxMs}` writes ahead of the
clock by X, the configured `timing.aheadMs`, at most `maxMs`, fixed for
the process's life. A tick's due time, earliest commit, bound and last
instant are each X earlier, and its start and end are not: a tick
commits from `end + M + K - X` on, before its end only where X exceeds
`M + K`, M the margin in force. The write lateness and earliest commit
it publishes are X lower, below 0 where X exceeds them. A replicated
instance configured with `aheadMs` above 0 is refused at start (exit
78): a set writes no earlier than the clock in this version.

A reader reads behind the clock, so a ring written ahead must still
hold the grains a reader takes. Once each output's flow is created or
opened, the runtime takes the ring's readable history H (`grainCount -
1` grains, or half the ring of samples) and the ring bound

```
H - max(2 tau, 12 ms) - D - catch-up - x - 50 ms,   at least 0
```

of a reference reader at the domain's tick period tau: D = `min(10 ms,
tau - w)` for video and 10 ms for audio, with the [starting w](runtime.md#replicas), x = `2g + J_w` with the clock
guard g and the writer jitter J_w of 0.2 ms, and the catch-up budget.
At 50p on libmxl's 200 ms ring (H = 180 ms) that is 47.8 ms with a
6 ms guard, and 105.8 ms for audio at 1 ms blocks. H comes from the ring the writer created or opened the flow
with, so it is known before the first write. Where X exceeds an
output's bound, the process writes nothing: it stays `starting` with
`mfdk_replica_start_held{reason="ring_short"}` at 1, logs
`replica.start_held`, and exits cleanly when stopped. While it waits
`/startupz` and `/livez` answer 200 and `/readyz` 503. X is never
lowered to fit. [`mfdk check`](../reference/check.md#history) prints the
bound and the history each rate needs. Every input is read as it is
written: no read mode follows a writer ahead of the clock.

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

The committed state of each input travels on a ring of its own beside
the slots: a `Change` names the input, the state, the committed flow
when it changes, and the first tick it applies to, and the reducer
pushes it before it covers that tick. A committed flow's black grain
or silence travels with it, rendered off RT, and the one it replaces goes back to
the opener. A
change from a tick already covered answers `Covered`, since a replica
may have computed that tick without it, and a full ring `Busy`. Once
tick k's params are taken, the lane takes every change from k or
earlier, so `process` sees the state in force at the tick's index.

The set's margin M travels the same way, on a log of the last 16
changes: a `Margin` names M and the first tick it applies to, the M of
the timing entry in force at that tick's start, and the reducer
pushes it before it covers that tick. Before it waits for tick k, the
lane takes the last margin change from k or earlier once the params
cover k, so k and every later tick are due at that M. The pull host's
clock thread reads the log for the tick it judges, covered or not, so
it withholds no tick by the M before when the function thread asks for
the tick late. A replicated lane so runs at the log's M from its first
tick, below its own floor too. A tick its params do not cover yet when
it is due under the M before is not computed at once: the hard-rt host
polls for them and takes the margin then, and the pull host withholds
it (`Preparation`) and runs it into scratch, so no replica commits a
tick at an M the others did not run it at.

A lowering of M by n ticks brings up to n ticks due at once. The leader
lowers M by at most the catch-up budget less one tick an entry, in
whole ticks, so a replica already one tick behind stays within its
budget; where the budget is one tick, video and data at 100 ticks a
second and below, M is not lowered at all. A raise moves no tick earlier and enters whole.

The writer token of an output names a tick and its holder, the thread
that runs `process` or the clock thread. Each claims the tick by
compare-and-swap; the holder releases it to the next tick after its
commit, so one thread at a time uses the libmxl writer.

Every ring is single-producer single-consumer, of fixed capacity,
allocated before the first tick. Push and pop never allocate, lock or
block. The rings of [telemetry topics](telemetry.md) overwrite their
oldest value when full. The ring indices, the covered horizon, the leak counter and each
writer token sit on 128-byte lines of their own. CI runs the loom
tests of `mfdk-rt` on amd64 and arm64: the ring, the params feed, the
writer token, the telemetry ring, the state handoff, the lane's start and the halt:

```sh
RUSTFLAGS="--cfg loom" cargo test -p mfdk-rt --lib --release loom
```

`RUSTFLAGS` gives every crate the cfg, so cargo compiles the whole crate
graph again rather than reusing a build without it.

## The tick loop

A lane is one clock domain: its schedule, params, input readers,
output writers, and the ticks computed but not yet committed. The
hard-rt host runs it on one thread; the pull host on the function's
own thread, beside a clock thread.

```mermaid
flowchart TD
  W["sleep until due, or a pending tick's next instant, a period at most"] --> S
  S["settle pending ticks in order"] --> N{"next tick"}
  N -- "not due" --> W
  N -- "beyond the catch-up budget" --> B["singleton: report a gap, queue its newest ticks withheld, skip to the newest; replica: stop"]
  N -- "due" --> D{"gate full?"}
  D -- yes --> W
  D -- no --> O["swap in reopened readers; read input heads"]
  O --> Q{"params cover the tick?"}
  Q -- no --> X["queued withheld: Preparation"]
  X --> V["poll the params"]
  V -- "they cover it" --> C["process into scratch"]
  V -- "not yet" --> W
  C --> S
  Q -- yes --> R["process: inputs read on demand, outputs in place or staged"]
  R --> G["read the inputs process did not; digest the failed ones"]
  G --> P[(pending)]
  X --> P
  P --> S
```

A [halted replica](faults.md#halting-on-a-fault) skips processing.
A tick computed into scratch still runs `process` even if the runtime
withholds the write.

The thread reads the input heads when it wakes for the tick, at or
after its due time. An input whose head has not reached the tick's index then has failed for
it, whatever arrives later, and the slices of a discrete grain are
judged when `process` reads it. A failed read hands `process` the
input's fill: the last good grain, held in a slot of the flow's grain
size, for `repeat`, an empty grain before the first (an event grain
without a valid envelope is not held); zeros for `silence`, as many as a
tick of the committed flow holds; an empty grain or envelope for
`empty`; the black grain of the input's committed flow for `black`, an
empty grain before the set commits one; nothing for `none`. A singleton
writes the same fills for a tick it withholds, `black` as the black
grain of its output's flow. For `constant`, the function supplies bytes
at set-up. See [fill rules](mxl-io.md#input-state-and-source) for the
fills each kind of port takes and the content checks.

A tick whose params do not cover it at its due time is queued
withheld, and computed into scratch slots once they do, before any
later tick. The gate on pending ticks is one while an output writes
grains, whose grain in place stays open until its commit, and the hold
ring's blocks when every output is audio, so an audio tick waiting for
its fence or its params does not hold the next ones back. Above depth 1
`process` writes the tick's grain into a staging buffer, which is
committed at the fence's answer, before the next tick computes.
A replicated profile without a fence is refused when the lane is
built.

A pending tick is settled by its fate:

| profile | condition | written |
|---|---|---|
| singleton | done by its bound | committed at its earliest commit |
| singleton | done after its bound, by its last instant | committed, a deadline miss |
| singleton | done after its last instant, or `Suspect` | each output's fill |
| singleton | withheld by the runtime | each output's fill at its last instant |
| replicated | the fence passes it, unless `Suspect` | committed |
| replicated | the fence refuses it, or is silent until its last instant, or `Suspect` | INVALID, zeros for audio |
| replicated | done after its bound | INVALID, zeros for audio, at its last instant |
| replicated | withheld by the runtime | INVALID, zeros for audio, at its last instant |

Each output keeps a last-committed-index guard: the head its next commit
moves the flow to, the grain's index or the exclusive end of the sample
range. The thread holding the output's token sets it before libmxl
commits. Own commits go in index order, as the token passes, so the
guard only rises. The output also keeps the head its last successful
commit moved the flow to. libmxl moves the head to the index of every
commit, any writer's. From the output's first own commit on, a head past
the guard is another process's commit, and from its first successful one
on, so is a head behind that last success, such as a grain still in
flight from a writer that should be gone. Either is a second producer of
the member flow id: the output writes no more, the lane reports it and
stops with `Stop::Foreign`, and the process ends with
`Lane::foreign_writer`, which names the flow, exit 73 `foreign_writer`.
Before the first own commit nothing is checked, so the commits of a
writer whose flow the output took over ([MXL I/O](mxl-io.md)) are not
counted. A head from the last success up to the guard is the output's
own, its newer writes failed.

```mermaid
stateDiagram-v2
  [*] --> Unarmed: flow created or taken over
  Unarmed --> Armed: first own commit sets the guard
  Armed --> Armed: own commit, the guard set before it
  Armed --> Foreign: head past the guard, or behind the last success
  Foreign --> [*]: lane stops, exit 73
```

The head is checked before every write, and by the hard-rt host at
every wake. On the pull host the clock thread's find reaches the step
at its next commit, and `next_tick` then refuses.

An input whose head stands still for 2 s, or 50 ticks if that is longer,
or that has no reader, goes to the opener thread, which reopens a flow
created again and sizes the input's held slot from the flow. One request
per input is unanswered at a time, and another follows no sooner than a
stall time later unless the answer was to hand the reader back, so no flow
is opened twice. A libmxl instance shares one reader per flow id, so the
old reader is handed back and released before the new flow is opened: the
tick thread hands it back before it asks again, and the opener takes that
request before it releases what was handed back. The tick thread releases
nothing: a reader or slot it replaces goes back to the opener.

A mount can bring a flow to the node only once a process there looks it
up by name, and can hold that lookup for seconds. The opener and the
arrival observer find flows in a directory listing, which never waits and
asks for nothing. While the listing lacks an input's flow, the observer
has it looked up by name on a `flow-lookup` thread, one per flow at a
time and one every 5 s, also after a flow the input read is gone. The
opener does the same for a flow an input is to switch to. A mount can also
stop bringing the data of a flow and leave its files, until a process
opens the flow's ring again. So the lookup opens the ring of a flow it
finds, and the opener asks for one also when an input's head stands still
over the data file the input reads. The input keeps its reader and reads
on once the head moves. The start does the same before the lane runs: it
lists, and has an absent flow looked up by name on such a thread. Apart from
a flow deleted between the listing and its open, no thread with a heartbeat
or a deadline waits for a lookup. A PATCH of the Connection API has a lookup
of its own and waits [up to 1 s](nmos.md#connection-api) for it.

The pull host's step claims every output's token for a tick before it
runs it and releases them at its commit. The clock thread claims the
tick of any output whose last instant passed unclaimed and withholds
it, so the heads keep moving while the function's thread is elsewhere.
`next_tick` still hands that tick out, late, and `process` computes it
into scratch. When the clock thread claimed one output first, the step
withholds the tick on the outputs it claimed before it releases them.
A panic in `process` withholds the tick. The step returns
[`Stop::Fault` to the pull loop](runtime.md#exit-codes).
A video or data commit sleeps until the tick is committed or withheld.

In a lane whose outputs are all audio the clock thread is the commit
stage, and the step claims no token. `process` renders tick k into
block `k % n` of each output's hold ring of n blocks, which the step
takes only once every output's token passed tick `k - n`, else the tick
is late and computed into scratch. The step's commit hands the tick to
the clock thread on a ring and returns at once. The clock thread takes
the lane's fence while it runs, commits a tick handed over once its
verdict is in, withholds each tick nobody handed over by its last
instant, and reports what became of every tick handed over, after any
write of it that failed.

```mermaid
sequenceDiagram
  participant S as step
  participant C as clock thread
  S->>S: process tick k into block k % n
  S->>C: hand k over; commit returns
  S->>S: process tick k+1
  C->>C: verdict for k: claim, copy block, commit, release
  C-->>S: token passed k: block k % n free for k + n
```

A tick handed over after the clock thread withheld it is reported as
withheld late. A tick the step withholds itself, late, without params or
faulted, or hands out and never runs, is handed over too and reported
by the clock thread, so a tick's report always follows its failed
writes on one ring; only a tick the full hand-over ring refuses is
reported by the step. Each output also keeps, per block, the tick
`process` opened it for, so a tick committed while later ones were
rendered writes its own block.

## Priorities

A hard-rt tick thread runs SCHED_FIFO in the band 41 to 49,
rate-monotonic: the domain of rank r, 0 for the shortest period, at
`49 - 2r`, never below 41. Where the kernel refuses SCHED_FIFO the
thread stays SCHED_OTHER and the errno is reported; `setup::thread` then
names the cause and lowers its nice value to -20 ([RT set-up](rt-setup.md)).

## Signal state

`mfdk::Signal<F>` holds a function's signal state, the `self` of its
`process`, built with `Default`. Its `process` calls the entry point
`#[mfdk::function]` emits, `mfdk_process`: non-generic and never
inlined, in the function's crate, so every host runs one compiled
`process`.

On a class-3 replica a running function can start from `Default` again:
where every engine heard holds a state from a misread, one
[resets it](commit-and-withhold.md#a-reset-of-the-memory). The parameters
and the function state stay. `Default` then runs on the reducer thread
beside the running lane, so one that takes long, such as loading a file,
leaves ticks without params, and past the catch-up budget the lane stops.
