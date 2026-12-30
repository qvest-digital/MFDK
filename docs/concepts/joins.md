# Joins, snapshots and restarts

A replica that starts with an empty store joins the set as a learner:
the leader sends it the log, or a snapshot of the state when the log it
needs is purged. A replica that restarts on its own store loads its
snapshot and replays the entries above it. Both end with the same state
the other voters hold, at one log entry.

## A join

```mermaid
sequenceDiagram
    participant J as joiner (learner)
    participant L as leader
    participant C as joiner's contact core
    L->>J: snapshot through entry n
    J->>J: decode into the state: format and config hash checked first
    alt another config hash or format
        J-->>J: refused, nothing written, exit 78
    else accepted
        J->>J: store the snapshot
        J->>C: Installed(n): every entry at or below n is settled
        L->>J: entries above n, at once or later
        J->>C: each entry stored and committed
    end
```

The diagram leaves out two calls `mfdk-replica` does not make itself:
`Store::bind_config` at start, and `Contact::restore` after the install
or the load. `restore` takes the state as it stands then. It merges the
timings and rank orders and replaces the clock verdicts, so its result does
not depend on whether entries above `n` reached the core before it.

## Join classes

A component's state class decides how a replica of it joins. Its
descriptor's `state.class` is `stateless` (class 1) or `unbounded`
(class 3):

- class 1: the component carries nothing from tick to tick
  outside its snapshot, so a joiner takes the snapshot and computes from
  the next tick;
- class 3: the component carries content from tick to tick
  in its signal state, so a joiner also takes that state from a donor
  and replays the ticks since: [A class-3 join](#a-class-3-join).

`stateless` is the default, and it is a promise: `process` computes a tick
from its inputs, the parameters and the replicated state alone, and keeps
nothing of an earlier tick, such as a filter's memory or a count of ticks.
The set relies on it: equal inputs then mean equal content, so an engine
that missed a read or joined commits its next good tick without comparing
states. If the promise is false, that engine commits other content than its
peer for the same ticks, and while the two cannot hear each other no
[unit hash](verification.md#unit-hashes) compares them. The later-start run
of the [golden rows](goldens.md) fails for such a function, as far as the
scenario makes the difference show. Declare a function `unbounded` that
keeps anything from tick to tick.

This version has join classes 1 and 3 only, the two values
`state.class` takes in `schemas/mfdk-descriptor-v1.schema.json`.

## A class-3 join

A class-3 component carries content from tick to tick in its signal
state, the `self` of `process`, which no snapshot holds. After the
snapshot, a joiner or a replica that resyncs takes that state, its
core, from a donor and replays the ticks since. The core is the signal
state as the function encodes it; the MFDK moves it as bytes. Caught up,
it goes on in [shadow](#shadow): it computes ticks and commits none.

```mermaid
sequenceDiagram
    participant J as joiner
    participant D as donor
    J->>J: seed: the snapshot it holds, else the initial state
    J->>J: hold its own purges
    J->>D: CoreRequest(horizon of the seed)
    D->>D: wait for a tick k0 whose successor starts at or after it
    D-->>J: CoreHead(k0, next, compute version, length)
    D-->>J: the bytes, in chunks
    break permanent core refusal
        J->>J: release purges, stop retrying and stay unbuilt
    end
    loop k0 + 1, k0 + 2, ... until caught up
        J->>J: replay: commands from the seed and the log, inputs from history
    end
    alt caught up
        J->>J: hand-off at boundary h: signal state after h - 1
        J->>J: drop the replay, releasing the purges; shadow
    else a snapshot of its own came due
        J->>J: drop the replay, releasing the purges
        J->>J: seed again as soon as the store saved that snapshot
    else failed otherwise and retried
        J->>J: drop the replay, releasing the purges
        J->>J: wait 1 s, doubling up to 30 s, then seed again
    end
```

- **Seed.** `Replay::seed` takes the snapshot the store holds, received
  or its own, and its horizon, the last tick boundary its state was
  reduced through; with none, the initial state while the log still
  starts at index 1. A snapshot whose state diverged is no seed. The
  request carries the horizon, so the seed holds no command of a tick
  the replay computes.
- **Donor.** `Contact::donor` names an engine heard and not held silent,
  of the joiner's key and config hash, built and not diverged, a
  committing one first. Where no engine heard has a signal state for 1 s,
  the joiner starts from the
  [initial one](commit-and-withhold.md#no-engine-with-a-memory).
  The core travels on the transfer channel
  (`Network::core`, `Endpoint::donate`): a head, then the bytes in
  chunks of 1 MiB. A core of more than the declared
  `state.signalMaxBytes`, which is at most `CORE_MAX` (256 MiB), or of
  another `COMPUTE_VERSION`, or one that does not decode, is refused
  for good. The joiner logs `replica.core_refused`, stops retrying
  and stays running with its state unbuilt, while the others go on. Delete its
  pod while [every other voter is ready](runtime.md#an-unready-pod): the new
  engine asks again. Refused again with `TooLarge` in the log, the state exceeds
  `signalMaxBytes`, and a version that declares more takes a new installation;
  with `Refused`, report it to the function's authors.
- **Replay.** The replay's copy of the command log takes the seed's
  state and every committed entry above it, tick by tick in apply order
  with the log's restamps and voids, as the live reducer does. It never
  runs ahead of the live reducer, waits for the decision on an
  unresolved entry, and takes nothing before it applied every entry
  committed by then. A decision that contradicts a command it took or
  held back fails the attempt. Its product state is its own and is
  dropped at the hand-off: only the signal state moves. Until then the
  joiner reports its state not built.
- **History.** Before the first read and at each replay tick, the
  joiner applies the [committed input state](verification.md#inputs)
  in force at that tick. A short input takes its declared fill and
  consumes no history. For each live input the joiner takes the
  shorter of the committed history and the local ring span when both
  are known, or whichever is known. It subtracts the read window
  (the fit requirement without the 50 ms reserve, floored at zero).
  The least time left bounds replay. With no known live span the
  budget has no history bound.
  Convert the offset `d` from input indices to time at the input rate.
  At 50 grains/s, one grain is 20 ms. With a 20 ms margin, that offset,
  9 ms of compute, 20 ms of catch-up and no upstream timing tag, the
  [history requirement](runtime.md#exit-codes) is 119 ms including the
  reserve. Replay subtracts a 69 ms window from the available span.
- **Speed.** `Budget::judge` judges the replay from its eighth tick and
  50 ms of input on. At its measured speed it must catch up while the
  first inputs it read stay in the history less the read window:
  `prepared + lag / (speed - 1) <= history`. A replay that misses it,
  or reads an input index the history no longer holds, fails as
  `replay_too_slow`: the joiner stays running and unready. A replay
  judged to keep the budget ends the report (`Attempts::kept`); no
  failure that ran no measurement does.
- **Purge hold.** The replay holds the joiner's own purges while it
  lives, so its store keeps the entries above the seed. A snapshot of
  its own that comes due meanwhile ends the attempt: the store's log
  share has room for no more log. Every end of an attempt drops the
  replay, which releases the hold, and the store then takes that
  snapshot, so retries never fill it.
- **Snapshot period.** After a snapshot of its own came due, the joiner
  seeds again as soon as the store saved it (`Retry::Saved`), with no
  wait, and the attempt counts toward no backoff. The next attempt
  then has the log's whole snapshot period, so a steady period shorter
  than the backoff does not starve the join; only one shorter than an
  attempt does. A run of attempts in a row that each end this way
  reports join progress, the state not built and no reason, until the
  attempts of the run, each counted from its core request to its end,
  together outlast the history less the read window: the bound the
  speed rule holds one attempt to. From then on it reports
  `replay_too_slow`, as a replay that cannot catch up does
  (`Attempts::too_slow`).
- **Backoff while too slow.** A joiner that reports `replay_too_slow`
  backs off before every attempt, whatever ended the last one, so it
  costs its donor at most one core copy a wait, one per 30 s once the
  backoff reached its cap. A snapshot that ends such an attempt also
  waits for the save. Once a replay keeps its budget, a snapshot end
  seeds again at once, and the next attempt has the whole snapshot
  period.
- **Failures.** A snapshot install, an entry the store lacks, a donor
  without a core, a transfer that failed, a decision against the copy,
  and a replayed tick that read apart or ran without the denormal mode
  fail the attempt too. Each of these retries on a fresh seed and
  core after the backoff; a refused core and an error the live state
  refuses as well do not.

### The donor's copy

The core is the signal state's raw bytes as `Snapshot` copies them
([Declarations](../reference/declarations.md#field-types)). The donor's
tick thread takes the copy once tick k0 has settled, committed or
withheld, and before tick k0 + 1 computes, so the copy delays no commit
of k0 and counts in no tick's compute; k0 + 1 computes from its end
(`hard::Step::settled`, `host::Class3`). A video or data lane
computes the next tick only once this one settled; an audio lane
computes it at its due, so the copy waits for a tick that settled by
then. The donor runs at depth 1, where a tick can settle before the
next one's due. The control side encodes the core from it off RT
(`mfdk_rt::donor`):

```mermaid
sequenceDiagram
    participant C as donor's control side
    participant T as donor's tick thread
    C->>T: request(horizon), with the buffer
    T->>T: tick k0 settled, next tick before the horizon: nothing
    T->>T: tick k0 settled, next tick at or after it: copy
    T-->>C: k0, next, the bytes or too large, with the buffer
    C->>C: Core { k0, next, COMPUTE_VERSION, bytes }, sent in chunks
```

- **Buffer.** One buffer of `state.signalMaxBytes`, allocated with
  every page written at start, before the process locks its memory, so
  the copy allocates nothing and takes no page fault. It travels with
  the request and back with the copy: one core at a time.
- **No late tick.** The tick thread never waits for a request.
  Admission bounds the declared size so that the tick after its copy at
  2 GB/s keeps its bound
  ([Descriptor](../reference/descriptor.md#admission)).
- **Too large.** A state whose copy needs more than the buffer is not
  copied; the answer carries its size, and the donor refuses the core.
- **Install.** The joiner checks the version (`Core::check`) and reads
  the core over a state built with `Default` (`signal::restore`), off
  RT: a skipped field keeps its default, a list takes the core's length
  and capacity, and a boxed slice the core's length. The tick thread
  allocates nothing but may move an allocation between fields, so a
  list's capacity and a boxed slice's length need not be the ones its
  own `Default` gave it. A core refused there leaves the state partly
  overwritten, no state to run.

### The replay thread and the hand-off

The replay runs on a thread of its own, never the tick thread and never
the reducer: `mfdk_rt::replay::run`, SCHED_OTHER under the denormal
mode. It starts with the core as its signal state, the state after
`k0`, and runs each tick from `k0 + 1` on:

```mermaid
sequenceDiagram
    participant R as replay thread
    participant D as donor
    participant H as input history
    participant T as tick thread
    R->>H: read tick k0 + 1's inputs: index k0 + 1 - d
    alt an index gone
        R-->>R: replay_too_slow
    end
    loop each tick k, holding the state after k - 1
        alt the tick thread last asked below k
            R->>R: prefault the state
            R->>T: offer (k, state) over the hand-off slot
            alt T asks for k
                T-->>R: taken: the state it replaced, dropped here
                R-->>R: handed over at k
            else T asks for a later tick
                T-->>R: missed: the offer back
            end
        end
        R->>R: advance the copy to k: reduce, derive
        R->>H: read tick k's inputs
        R->>R: process, unless the commands halt k
        break process panicked
            R-->>R: fail attempt at k, discard the copy
            R->>D: request a fresh core past k on retry
        end
        R->>R: judge the pace
    end
```

- **Faults.** A panic in `process` fails the attempt at that tick
  (`replay::End::Fault`): the set may not share it, so the copy does not
  go on with the state the panic left, and the next attempt takes a core
  past the tick ([Faults](faults.md#the-fault-record)).
- **Halts.** A tick the commands halt is not processed on the tick
  thread, so the replay reads its inputs but runs no `process` on it
  either (`replay::Log::halts`), and hands on the state the set holds.
  It asks the same test the tick thread asks, over the copy's commands
  (`Commands::halt_intervals`).
- **Prefault.** Before each offer the replay thread writes once every
  page of the state that `restore` left unwritten, a list's spare
  capacity included (`Snapshot::prefault`), so the tick thread takes no
  page fault when a list grows into it.
- **Copy.** `replay::Log` is the replay's copy of the command log: the
  replica crate's `Replay`, which takes tick `k`'s commands, runs
  `reduce`, and whose product state `derive` turns into the params.
  While it cannot take a tick yet, the replay asks it again.
- **History.** `replay::History` reads each input by index, at the
  indices the tick thread reads for that tick: shifted back by the
  content offset `d`. A read whose index aged out of the ring, or whose
  slot holds a later index, ends the attempt as `replay_too_slow` at
  once, and so does a grain that
  [went bad while `process` used it](mxl-io.md#input-state-and-source). The reads of the first tick, `k0 + 1 - d`, are checked so before
  the copy advances, so a core that arrived too late fails before any
  work. Any other failed read follows the tick thread's rule: an index
  not there yet is waited for until the tick is due, then the input's
  fill stands in.
- **Input state.** The copy also holds each input's committed state and
  flow. It hands them to the history as the reducer hands them to the
  tick thread: the core's before the first tick's reads are checked,
  then each tick's once the copy advanced to it. An input the set took
  down or refused is not read, as on the tick thread, so its ring bounds
  nothing, and `process` sees the state and the fill the lane would hand
  it.
- **Reads apart.** The replay never runs a tick the tick thread would
  fail apart on, whose state would not be the one the set's other
  replicas computed. A tick with an input whose committed flow the
  replica cannot judge, or whose history flow has another digest than
  the committed one (`History::digest`) while the input is live or has
  a repeat fill, ends the attempt as `End::Apart` before `process` runs
  it. A history that reads no flow of an input reads none apart: the
  read fails as a read without a reader does on the tick thread.
- **Pace.** After each tick the copy judges the ticks run, the input
  time they hold and the wall time since the replay started, with
  `Budget::judge`; too slow ends the attempt as `replay_too_slow`.
- **Denormal mode.** A tick run without the mode, or one `process` left
  changed, ends the attempt: its state would differ from the other
  replicas'.

A stop ends the attempt (`End::Stopped`), and names the tick of an
offer still out: the tick thread may still take it, so the next attempt
on the same slot waits for its answer first, and a `Taken` there is a
hand-off at that tick.

The hand-off slot (`mfdk_rt::handoff`) holds one offer at a time and
one answer. The tick thread asks for each tick's state from its first
tick on, where it would run `process`. Asked for tick `h`, it takes the
offer for `h`, runs `h` on it and hands back the state it replaced;
asked for a later tick, it hands the offer back, and the replay goes on
from it. The tick thread neither allocates, frees nor blocks in the
slot. The replay offers only while the tick thread last asked below the
tick, so it offers once it caught up, and the hand-off is at the first
tick boundary the tick thread had not reached. A reset plan closes the
slot (`Taker::close`): the offer held goes back, none is taken after,
and the replay ends as at a stop.

### In the runtime

A replica of a function whose signal state is unbounded joins on the
hard-rt host. Its tick thread, a donor thread and, on a joiner, a
replay thread share the replica's `built` flag:

```mermaid
flowchart LR
    T[tick thread] -- copy after each tick --> D[donor thread]
    D -- core --> P[joiner]
    R[replay thread] -- offer --> T
    P -. core .-> R
```

- **Built.** A replica that starts the set is built from then on,
  and one that reset at a restart empty's start tick from that tick
  ([reducer](reducer.md#restart-empty)). That one takes the default
  state as a joiner takes the set's: no longer diverged for the ticks
  it decided without a state, and withdrawn until it resumes on a unit
  that matches the set's. A built replica's
  tick thread copies the signal state into the donor buffer once a
  tick settled that no fault or command halted, while a core request
  waits whose horizon the tick's boundary reaches, and the donor thread
  answers the request with it. While its last tick halted, the donor
  refuses a request as not built, and the joiner asks again later. A donor
  halted on [a command that already
  stood](faults.md#an-engine-that-faults-alone) refuses every one. A
  joiner starts unbuilt. Its tick thread takes each tick's params but
  runs no `process`, and withholds the tick as suspect (`no state
  before the hand-off`) until it takes the replay's offer; from that
  tick on it is built like any other.
- **Replay.** The replay thread runs the attempts: it seeds a replay of
  its own store, asks the donor `Contact::donor` names for a core,
  installs it on a fresh `Default` and runs `mfdk_rt::replay::run`. The
  copy of the command log (`class3::Reducing`) reduces the seed's state
  with the commands it takes and derives each tick's params from it,
  with the live reducer's `reducer::Reduction`, and takes no tick the
  live reducer has not reduced through. A fault in `reduce` or `derive`
  fails the attempt at its tick, as a panic in `process` does, and a fault Void
  that restores the state from before the fault is loaded into the copy
  as into the live reducer. The history reads the inputs through a
  libmxl instance of the replay's own, since an instance holds one
  reader per flow, and the outputs go to scratch.
- **Ends.** A hand-off marks the replica built and reports it to the
  peers (`Contact::took_state`). Missing its state, the joiner counted
  as diverged on every tick it decided; the hand-off ends that
  divergence, as a snapshot install ends one, and puts the voter in
  [shadow](#shadow), withdrawn until it resumes. The decider reads the
  missing state under the lock the hand-off takes, so a tick decided
  across the hand-off does not diverge the joiner again. A stop ends the
  join, and so does a reset plan, which closes the hand-off slot. Every
  other end fails the attempt into `Attempts`. A seed or a
  replayed entry this binary cannot read, a snapshot of another config
  hash, an entry or a stored state that does not decode, or a command
  digest it does not carry, exits the process with that error's code,
  78, as a start on the same store does. A core refused for good leaves
  the replica running unbuilt.

## What a snapshot carries

`Commands`, the replicated state of the command log, encodes as one
snapshot:

```text
SNAPSHOT_FORMAT | config hash | admission | pending commands |
boundary | function state | last applied | restamps | fault Voids |
diverged | observations | changed | unapplied | commands applied |
commands faulted on
```

- **Format.** A build reads and writes one snapshot format. A snapshot
  of another is refused, exit 78.
- **Config hash.** The hash of the instance's `breaking` values, its mode
  and its family member names. A replica of another config hash refuses
  the snapshot before it writes anything, exit 78. `Store::bind_config`
  binds a store to the config hash on its first call, and refuses
  another hash with exit 78, leaving the store as it is.
- **Unapplied.** The targets of pending cancels that were cancelled or
  refused, so the decision on such a cancel does not take them for
  applied.
- **Changed.** The apply point of the last command that changed the
  function state, or of the last fault Void, which the view's cursor
  names
  ([Command HTTP API](../reference/http-api.md#the-view)).
- **Last applied.** The id of the last command applied to the function
  state. A replica restarting with a fault record compares it with the
  record's ([Common-mode faults](faults.md)).
- **Fault Voids.** The fault Voids still to take effect, by log index,
  each at its apply point A_v with its restamp count. A replica restored
  from the snapshot takes each at its A_v, which a later restamp moves
  ([Common-mode faults](faults.md)).
- **Observations.** The timings from each apply point, the timing the
  set started with, input liveness, history and flow, the clock verdicts
  and the committed rank orders, and the values and counter resets
  written through [IS-12](nmos.md#is-12-device-model), and the command
  entries held back past their apply points. The starting timing is never
  dropped, nor are the largest w, g and M of all timings, by which a
  [silence](commit-and-withhold.md#evidence) counts.
  The rank order in force at the snapshot's boundary and every later one
  stay, and the first naming of each of the last 16 keys, since a tick
  is of the key in force at its outputs' last
  [switch point](commit-and-withhold.md#version-mismatch), which lies
  before it. Older ones are dropped with the boundary.

## Membership

The log's voters grow and shrink by two at a time, so their count stays
odd, up to the member cap. An engine adds only the slots its own pod
template names, so an instance grows
[in two upgrades](../guides/customize.md#change-the-number-of-engines).
openraft moves through a joint configuration, and the contact core counts
both halves meanwhile, and each earlier configuration a little longer
([The fence](contact.md#the-fence)). An
engine that joins commits its first tick about w + 2g
([Timing](verification.md#timing)) after the new configuration committed, one
that leaves its last when its log stores the joint one: until then, and
from then on, not every voter asks it what it did with a tick.
`membership::next` names the next set.

```text
3 --(two learners caught up)--> joint(3, 5) --> 5
5 --(two voters leaving)------> joint(5, 3) --> 3
```

A learner is promoted only once the set's first timing entry committed,
once its log holds the leader's commit index, and while it reports the
leader's config hash.

openraft leaves a change in its joint configuration when the leader that
began it loses leadership before the second step commits. Every
election, commit and clock check then needs a majority of both halves.
After a slot swap the old half still names the replaced incarnation, so
one more voter lost leaves that half no majority and the set no leader.
A leader whose joint configuration committed changes it to its new half,
and adds no learner before: a learner's entry would need both halves.
A configuration counts as committed once the replica applied its entry,
which only a committed entry is; one appended and not yet applied does
not.

## The contact core after an install

The contact core judges each entry it knows: awaited, held in time or
unresolved. Entries at or below a snapshot never commit in the joiner's
log, since the snapshot replaces them. On `Change::Installed(n)` the core
drops every entry at or below `n`: none is listed, awaited or unresolved
any more, and none degrades a later tick. What still applies is the
snapshot's pending set. The exception is an entry the snapshot's replica
held back past its apply point: the function state lacks it, so the core
holds it unresolved, and the ticks from its apply point on stay degraded,
until the leader decides it. The snapshot replaces the function state, so a
replica that diverged no longer is; it stays withdrawn until it resumes.
Two things are the caller's. A snapshot carries no signal state, so a
function that keeps one reports its state not built until that state
is handed over. And a unit that began before the install holds samples
computed under the old state, so the caller records no such unit: its
hash would diverge the replica again. The core then takes the
snapshot's timings, clock verdicts and rank orders with
`Contact::restore`; the entries that committed them lie below the
snapshot. A rank order taken so
counts as learned in time. An order the core already took from a commit
above the snapshot keeps the flag that commit gave it, in time or late.

## Peers

The contact core holds a slot for each member and learner of its
configuration and for each other peer it hears, up to its capacity. A
configuration change drops the slot of every peer that is neither a
member nor a learner of the new configuration, so a replaced member's
slot goes to its replacement. A removed voter that keeps reporting takes
a free slot again while one is left, until the next configuration
change.

## Shadow

A replica in shadow computes ticks but commits none. Its peers
can commit through on that evidence. For [resumption](verification.md#resume)
only whole units computed in shadow count. A sampled video hash cannot
decide resumption. An audio unit is a page. L2 outputs produce no hash.

For each output, comparison starts with units begun at or after its
first tick reported in shadow. A matching whole unit can end shadow,
as can a rank order learned in time that names the replica first
(`Contact::set_shadow`). A page begun before shadow contains samples
the joiner did not compute, so it cannot decide. This comparison is
what catches a joiner whose replay computed from wrong audio: while its
units differ from the committed ones it stays in shadow or diverges, but
a wrong state no compared unit shows, a rank order that names it first,
or a function with L2 outputs alone lets it commit unnoticed. The replica
decides each tick in shadow as it comes due, before the peers that
commit it have reported it, so the contact thread compares the unit
again as each of their reports arrives (`Contact::await_unit`); it
commits from the next tick it decides. With an audio output that tick can
lie in the middle of a page, and the
[merged output](limits.md#the-output-stops-or-pauses) can then lack the
rest of the page. It keeps the oldest units it awaits, as many as a
report carries, until a report reaches them or none can any more: a
committer's report carries its newest units, and those can lag the
replica's own by more than that many. A report that
arrives late can carry several such units at once: one whose hash
differs from the committed one diverges the replica, even beside an
older one that is equal.

A tick withheld in shadow is hashed on the tick thread, as
[Resume](verification.md#resume) describes. A replica whose outputs are
all L2 hashes nothing: it leaves shadow unverified once a tick withheld
there completes, on every output, a unit it computed whole in shadow
after its state was established, its join done with its state built and
its key the one in force (`Contact::leave_shadow_unverified`). A class-3
hand-off starts the join again, so a unit begun before it, which holds
samples computed without the state, does not count.

```mermaid
sequenceDiagram
  participant S as replica in shadow
  participant P as committing peer
  S->>S: tick k due: withheld, unit k hashed on the tick thread
  P->>P: tick k due: committed
  P->>S: report: tick k committed, unit k
  S->>S: unit k equal: resumes, shadow ends
  S->>S: tick k + 1 due: committed
```
