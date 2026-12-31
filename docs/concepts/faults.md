# Common-mode faults

A fault is a panic, a crash or a resource failure in the function's own
code: `reduce`, `derive` or `process`. A rejection `reduce` returns is
not a fault. It is a result every replica records alike, and the state
stays as it was. A fault is no result: nothing from the call that
faulted is applied.

A fault can be the function's, raised on every replica alike, or one
replica's, such as a local resource failure. The leader tells the two
apart from what each engine voter reports, so neither becomes a
divergence between replicas.

If processing stops, check the [fault record](#the-fault-record),
[when a corrective command helps](#halting-on-a-fault) and
[rollback restrictions](#replay-failures-and-rollback). An idle engine
can also have a [held start](runtime.md#the-lane) or a
[permanent core refusal](joins.md#in-the-runtime).

## Reduce and derive

`reduce` runs on a copy of the state (`mfdk::apply`). A panic in it drops
the copy, leaves the state as it was and returns `Fault::Panicked`; a
state the build cannot encode returns `Fault::Build`. `mfdk::derive`
returns `Fault::Panicked` for a panic in `derive`.

| `reduce` | result | state |
|---|---|---|
| `Ok`, the copy encodes within the bound | `Effect::Applied` or `Effect::Unchanged` | the copy |
| `Err(Reject)`, or the copy breaks the state type or its bound | `Effect::Failed(code)` | kept |
| panic | `Err(Fault::Panicked)` | kept |

The catch is `catch_unwind`, which catches only a panic that unwinds.
mfdk-describe refuses to build with `panic = "abort"`, which CI checks.

The offline harness and golden mode take a panic in `reduce` as a fault
too: the run ends with `Error::Fault`, naming the command's index
([Golden rows](goldens.md#golden-mode)). The replay thread of a join
catches a fault in `reduce`, `derive` or `process` of its copy, and
fails the join attempt at that tick: the set may not share the fault,
so the next attempt takes a core past it. A fault in `reduce` comes back
on each attempt while the log holds its command
([Joins](joins.md#the-replay-thread-and-the-hand-off)).

## The fault record

After a restart, look for `fault.record` in the log.

A valid `<store>/fault` record with a different format or an unknown
flag bit stops startup with exit 78. After a rollback, deleting that
file loses any halt it records and can replay the faulting tick.

### Recording a crash

A fault that kills the process on a thread that holds a slot of the
record is recorded before the process exits, in a file a container
restart keeps (`mfdk_rt::fault::Record`). Every thread that runs the
function's code records its crashes: it arms a slot once and enters each
call on it. No other thread holds a slot.

The first `derive` runs before the start tick is chosen. Its record
names the loaded state's boundary and last command, with no commands
applied by the call. A restart with any fault on file skips this call
so the reducer can halt on the record before deriving again.

| Thread | Of | Calls entered |
|---|---|---|
| start thread | a replica or a singleton | first `derive` of the loaded state |
| reducer thread | a replica or a singleton | `reduce`, `derive` |
| tick thread | a hard-rt domain | `process` |
| pull thread | a soft-rt pull domain | each `PullTick::run` call, the function's work on a tick |
| replay thread | a [class-3 join](joins.md#a-class-3-join) | `reduce` and `derive` of its copy of the commands, `process`, each flagged `replay` |

When `PullTick::run` catches a panic, it writes the record before
[returning the error](runtime.md#exit-codes) so a restart halts there.
It reports a failed write once on stderr. Code on the pull thread outside `run`, its
set-up and the code between ticks among it, and threads a function or a
library starts are not recorded.

The caller takes these steps:

```text
start      Record::open(path) -> the fault an earlier run recorded, if any
           install(record)       SIGSEGV SIGBUS SIGILL SIGFPE SIGABRT
per thread record.arm() -> Armed   records the stack's guard page, and
                                   sets up an alternate signal stack
                                   with room for the kernel's signal
                                   frame and the handler, in place of a
                                   smaller one, until the Armed drops
per call   armed.enter(stage, tick, last, applied) -> InCall
                                   copies, allocates nothing
           the function's code
           InCall drops            the call is left
a panic    caught while the InCall lives -> in_call.write()
```

### Signal delivery

The handler writes what the thread a signal arrived on was doing:

```mermaid
flowchart TD
  s[a signal on a thread] --> h{holds a slot?}
  h -->|no| b{the action the signal had before install}
  b -->|a handler| c[it is called, with SIGABRT at its action from before install: in a Rust main, std's names the thread whose stack overflowed]
  c -->|returns| a[this handler is set again]
  b -->|ignored, and a process sent the signal| i[ignored]
  b -->|the default, or ignored but raised by the kernel| d[the default action]
  h -->|yes| o{another process sent it?}
  o -->|yes| d
  o -->|no| e{a call entered?}
  e -->|yes| w[the call's fault, with the signal]
  e -->|no| k{the record holds a call's fault?}
  k -->|yes| d
  k -->|no| n[a fault of no call, with the signal]
  w --> d
  n --> d
```

On a thread that holds no slot the record stays as it was, and the
signal goes to the action it had before install, as without the record.
A handler is called in its form, with its mask, `SA_NODEFER` and
`SA_RESETHAND`, on the stack the record's handler runs on; `SA_RESTART`
is the one the action had at install. If it returns, the record's
handler is set again for the signal, so a later fault on a thread
holding a slot is still recorded. An action the handler set in its own
place, as std's sets the default one after a signal it does not report,
is what such a thread gets from then on, and a handler that sets itself
again under `SA_RESETHAND` takes every signal.

A handler set after install stays: one that takes the signal on to the
record's handler, and one for SIGABRT. Kept as the action from before
install, the first would call the record's handler, which would call it
again, until the stack overflowed.

While that handler runs, SIGABRT has its action from before install, on
every thread, where the record's handler is SIGABRT's action. std's
handler ends in `abort()`, on the alternate stack the signal arrived on.
Taken by the record's handler, that SIGABRT would put a second signal
frame on the same stack. std sizes the stack as the larger of `SIGSTKSZ`
and `AT_MINSIGSTKSZ`, the most the kernel's frame takes on the CPU. With
AVX-512 state two frames and the handlers do not fit in it, and the
kernel kills the process with SIGSEGV. A thread that holds a slot gets a
stack of `AT_MINSIGSTKSZ` plus `SIGSTKSZ` from `arm`, the size the
kernel's documentation gives, in place of a smaller one until the slot
is freed.

A handler from before install that raises another of the five signals
itself, on a thread that holds no slot, nests a second pass of the
record's handler, and a second signal frame, on the stack the first
signal arrived on. On std's stack the two frames with AVX-512 state and
the handlers do not fit either, and the kernel kills the process with
SIGSEGV, where without the record the handler's own outcome would have
stood. No record is lost: a thread that holds a slot never passes a
signal on.

A fault of no call never replaces a call's fault: one an earlier run
left, one this run wrote until `Record::clear`, or one being written at
the same time. A replica halted at a call's tick that then faults in the
runtime's own code still halts there on restart.

A SIGSEGV the kernel raised for an access in the guard page below the
thread's stack is recorded as a stack overflow, and the handler also
writes one line to stderr, such as `mfdk: stack overflow in process`. A
SIGSEGV the process sent itself, with `raise` or `kill`, is a signal
like any other, whatever its address field holds. The process then dies
of the signal with its default action. On a thread that holds a slot the
handler replaces Rust's own stack-overflow message.

A signal another process sent, with `kill`, `tgkill` or a queued signal,
is no fault of the call it interrupts, though it can land on a thread
that holds a slot: the record stays as it was, so a restart does not
halt at that call's tick, and the process dies of the signal's default
action. A signal sent with `kill` or `tgkill` carries `SI_USER` or
`SI_TKILL` and the sender's pid, which the kernel sets. A queued signal
carries `SI_QUEUE` and the pid its sender wrote, which any process may
set to the receiver's own; such a signal is recorded. Every other code
is recorded. The kernel raises a fault with a positive one, and a source
the process armed itself, such as a timer, sets a negative one. Any
process allowed to signal this one can also queue a negative code other
than `SI_TKILL`, such as `SI_TIMER`, with any pid. No pid is compared
for these codes. A timer's `SI_TIMER` holds none. `SI_ASYNCIO` holds
the pid of the process that started the I/O, and `SI_MESGQ` that of the
process that sent the message to the queue, often another one:
comparing it would drop a notification the process armed.

A record holds the cause (a panic, a signal by number, or a stack
overflow) and the call, if one was entered: the stage, the tick, the
last command applied before the tick, the commands applied in it, the
first 64 by id and their count, and whether a replay thread entered it.
The write is one `pwritev` and one `ftruncate`, with no lock and no
allocation; a call's write waits only for a write of no call under way,
and lands after it. A thread holds one slot; arming a second one fails.
A record that is empty, cut short or fails its checksum reads as none.

`Recorded::halts` gives the tick a replica restarting with a record
halts at: the faulted call's tick, when the command its state applied
last before that tick is the one the call names (see below). A fault of
no call, or of a call a replay thread entered, halts nothing. `Record::clear` empties the record.

## Halting on a fault

| Condition | What happens |
|---|---|
| Processing halted | The replica withholds ticks but continues reducing commands. |
| One engine halted while the others go on | It [leaves for a resync](#an-engine-that-faults-alone), with no command needed, unless a panic halts it before it committed a tick since its start: then it waits for a command. |
| A later tick applies a command | Processing retries from that tick. A corrective command can let it resume. Past a fault in `reduce` the ticks lack its command, and [commit only on evidence](#retrying-past-an-undecided-fault) until the verdict. |
| Startup finds an unsupported [fault record](#the-fault-record) format | The process exits 78. |

`timeline::Commands` holds the halt from the faulting tick:

| fault | how it reaches the timeline | the commands it falls on |
|---|---|---|
| `reduce` | the reducer hands the position it faulted at to `Commands::record` as `Reduced::fault` | that command, held back from the state |
| `derive` or `process` | `Commands::halt(stage, tick, None)` | those the tick applied |
| a restart with a record | `Commands::halt` with the record's stage, tick and first command, see below | as above |

A replica restarting with a record halts only on the state the fault
was raised on. The restored snapshot may be older than the faulted tick,
so the replica compares on the state reduced up to the tick boundary
before it:

```text
restore the snapshot, replay the log
  (the reducer waits until the log follows a leader and applied the
   newest commit a voter it heard reported)
advance up to the tick boundary before the record's tick, one tick
  boundary at a time (Reducer::restart)
Recorded::halts(Commands::last()) names the tick
  -> Commands::halt(stage, tick, the record's first command)
     the tick is reduced to first, then halted on
otherwise -> no halt: the state differs from the one that faulted
```

A crash on a class-3 joiner's replay thread is the joiner's own: the set
ran that call, or voided a crash it shared. Its record halts nothing, the
joiner's live reducer included. The next join attempt asks for a core
past the record's tick (`class3::core_request`), so its copy starts after
that tick, does not run the call again, and takes its halts from the log
and the core, as its donor does. A fault the replay thread catches, in
`reduce`, `derive` or `process`, fails the attempt the same
way (`join::Failed::Fault`). Where the set shared the fault, its donors
halt there, so the core past it carries the set's outcome:

```text
replay thread dies in a call for tick k -> record: the call at k, replay
restart -> Recorded::halts is None: nothing halts
replay thread catches a fault at tick k -> the attempt fails: Fault { at: k }
next attempt -> CoreRequest { horizon: max(the seed's, k + 1) }
             -> the core covers tick k, the copy replays from the tick after
```

### Replay failures and rollback

Each attempt that fails on a caught fault logs `replica.replay_fault` at warn,
with the stage and the tick
([Observability](../reference/observability.md)). The fault is in the
function's own code: report it to the function's authors. If every
joiner logs it, roll the function back to a version that joins, unless the
update completed and [added a
command](limits.md#which-updates-keep-the-output). With one
joiner, move the engine
once to a free node that holds none of the set, while [every other voter is
ready](runtime.md#an-unready-pod): a fault there too is the
function's, else it is the first node's.

`helm rollback` runs no roll gate. An upgrade to the older version does:
at N = 3 and 2 + W the gate refuses it while the joiners are down, since
taking an up voter leaves no majority up. That upgrade sets
`mfdk.rollGate.skipOnce` to the chart version it installs
([Roll gate](../reference/chart.md#roll-gate)), which skips every check of
the gate.

The record names the command applied last before the faulted tick: the
reducer captures `Commands::last()` before it takes each tick's
commands, and hands it to the tick thread with the commands the tick
applies, which the thread enters with each call. The record is cleared
once a tick at or after its fault ran `process` without a fault: the
state has moved past it. While the restart halts at the fault, the
record stays, and a restart then halts again, until the engine [leaves for
a resync](#an-engine-that-faults-alone).

The reducer runs ahead of processing, so the snapshot can also sit past
that boundary, and a state restored from it cannot be reduced back to
it. Unless no command applied from the faulted tick up to the
snapshot's boundary, `Commands::last()` is then not the record's, and
the replica restarts unhalted with the commands the fault fell on
applied. That is bounded and does not crash-loop: if the restored state
faults again, that fault is recorded on it, and the next restart halts
on it. A Void, the [verdict](#the-leaders-verdict) that takes a command
out on every replica, of one of the commands diverges the replica.

A record whose first command is no longer pending, because a verdict
voiding it committed before the restart, halts nothing: the tick no
longer applies what faulted.

In the diagram A_v is the instant a Void applies at. A Void that reached
the replica too late for it is held unresolved, until the leader
restamps it, which gives it a later A_v, or lets the command stand.

```mermaid
stateDiagram-v2
  [*] --> Halted: a fault at tick t
  Halted --> Retrying: a command applies at a later tick u
  Retrying --> Halted: another fault
  Halted --> Restored: a Void for each command it falls on
  Retrying --> Restored: a Void for each command it falls on
  Restored --> Resumed: the tick at A_v, each Void held in time
  Restored --> Restored: a Void held unresolved is restamped, to a later A_v
  Restored --> Diverged: a Void held unresolved stands
  Retrying --> Resumed: it falls on no command, tick u processed
  Halted --> Diverged: one of them stands, or it faulted alone on no command
  Retrying --> Diverged: one of them stands
```

`Commands::halts(t)` says whether processing halts at tick `t`; the
replica withholds such a tick (`withhold::Computed::halted`) and
withdraws. It keeps reducing, and retries processing from the first tick
after the fault that applied a command, including one the reducer
applied before the fault was raised, so a corrective command is a way
out. A later fault halts again; the first stays the one reported until
the leader decides it.

### Retrying past an undecided fault

A tick retried after a fault in `reduce` is computed without the command
`reduce` faulted on, while a replica that applied the command commits the
tick with it. Until the verdict the digest of such a tick names each
command held back so (`Commands::digest`), and the tick
[commits on evidence](commit-and-withhold.md) alone:

| the others | the retried tick |
|---|---|
| faulted on the same commands | commits through on equal digests |
| one committed it with the command | withheld |
| a majority holds them silent | commits through on their silence |

The leader's verdict ends this: a Void takes the command out on every
replica, and a command that stands diverges the replica, which resyncs.
A snapshot taken before the verdict lists the commands held back, and an
engine that installs it awaits the verdict as the faulted one does.
A fault in `derive` or `process` leaves the tick's commands applied, so a
retried tick names none. A singleton has no replica beside it and commits
its retried ticks as they are.

The timeline keeps the state from before each tick that applied
commands, off the tick thread, until `Commands::processed` reports the
tick processed, and past that while a fault falls on the tick. While a
`derive` or `process` fault awaits its verdict, later ticks keep only
the commands they applied, not a state. Once every command the fault
falls on is voided, the state from before the fault's tick returns and
the commands applied since are pending again; a command `reduce`
faulted on just leaves. Either way processing halts until the tick at
A_v, the latest apply point of those Voids, also on a replica that a
retry had resumed, so every replica that faulted alike resumes at that
tick on equal state. That is the state the commands set: where `process`
panicked on every engine, the set also
[resets the signal state](commit-and-withhold.md#a-reset-of-the-memory).
A later fault, such as one in `reduce` on a command
pending again, halts from its own tick. While that hold still halts
processing, the later fault's Voids extend it: processing resumes only
at the latest A_v of every Void in force, and past it while any of them
is held unresolved. A fault that falls on no command ends once a later
tick is processed.

Until processing resumes, the reducer's take reaches into the hold only
at its end, the latest A_v among the Voids applied so far, and then
takes the hold's commands in one step. The hold is the replica's own,
from its own fault, so a snapshot does not carry it, and the snapshots
of a replica in a hold and of one that never faulted are equal at the
same log index from A_v on. A replica that installs a snapshot or
restarts during a hold takes the hold's commands at their ticks, and a
later Void of one of them marks it diverged: loud and bounded, it
diverges and resyncs once. The leader writes one entry per Void, so a
replica can take between two Voids of one fault. Each Void has its own
A_v, stamped at least the lead past the estimate, or it is not written.
A later Void with an A_v no later than the hold's end therefore commits
before the take reaches into the hold, and finds the hold's commands
pending, as on a replica that applied the Voids together. One with a
later A_v commits before every replica takes the tick at its own A_v. A
replica whose narrower fault resumed before such a Void, and which has
applied the command it voids, is marked diverged and resyncs.

A Void takes effect at the `Commands::record` of a take that reaches
A_v, unless the replica holds it unresolved: it learned the Void's
commit past its apply deadline, as every voter does when the commit
waits for a new leader longer than the lead. The replica then halts
past A_v until the leader decides the Void, as it decides any entry
held unresolved:

| some engine voter took the Void in time, or A_v is at or past the restamp point | none can take it in time any more |
|---|---|
| it stands: where a voter took it in time, a replica that held it unresolved has reduced past A_v and is diverged; where A_v is at or past the restamp point, none has | `Decide` restamps it to a new A_v, at which every replica it halts resumes |

None can take it in time once every engine voter processed past A_v or
holds it unresolved; a voter its fault halted never processes past it.
A Void is restamped however often it was late, never voided, so a
common-mode fault diverges no replica across a change of leader. A
replica that held the Void in time but processed the tick at A_v before
it took effect cannot resume there, and is diverged.

The replica reports its fault in the report's top-level `fault` field
until then: the stage, the tick, and the first and last command it falls
on by slot.

## On a replica's tick thread

Every replica opens the record at `fault` in its store directory,
`MFDK_STORE`, and installs the handler at start; a fault the record
holds then is logged as the `fault.record` event, with its cause and
call. The tick thread of a hard-rt domain arms a slot and
enters each `process` call with the tick's start, the command applied
last before the tick and the first 64 the tick applies, so a fatal
signal in it is recorded with them. A panic in `process` does not end
the process, and writes no record:

```text
tick thread                             decider thread, off RT
  halted at the tick? -> skip process     faulted ticks -> Commands::halt,
  enter the call                            their panic payloads dropped
  process                                 Commands::halt_intervals, on a
  a panic: halt from this tick at once,     change -> the halt the tick
    hand the tick to the decider            thread reads
  a skipped or faulted tick               a tick skipped or halted
    -> the fence, marked skipped            -> withheld, not processed
                                          any other -> Commands::processed
                                          the fault -> the replica's report
```

The tick thread reads the halt without a lock, in one attempt per tick:
a read that overlaps a publish keeps the last whole one. It halts from
its own faulted tick until the decider has the commands halted there and
a whole read shows it, so no later tick runs `process` on the state the
panic left. That view can lag the commands, so the tick thread hands
each tick it did not run to the fence marked skipped, and the decider
withholds it whatever the commands say. Such a tick is also `Suspect`
to the lane, which never commits one. The faulted tick and every tick
the commands halt are withheld as well (`withhold::Computed::halted`).
The fault is in the replica's report once its state was reduced to the
faulted tick.

The reducer gives each tick it reduces while the commands halt it a
slot without params ([The live reducer](reducer.md)), and the tick
thread does not run such a tick: the lane withholds it with reason
`halted`, without asking the fence. A tick whose params were on
the ring before the commands halted it reaches the halt the tick thread
reads, and is withheld with reason `suspect`. A panic in `process` thus
shows `suspect` for the faulted tick and the ticks reduced before the
decider halted the commands, and `halted` for those after. A fault in
`reduce` or `derive` halts the commands before the reducer pushes the
faulted tick's slot, so that tick and those after it show `halted`.

The leader decides the commands the engine voters' faults fall on each
turn (`Leader::faults`). A tick's hold cap is the instant
`withhold::step` keeps its status in the reports until: its hold end
`due + K + D + w`, kept by the clock offset `2g`, with the lane's due and
K for the tick and the contact timing in force at its start, on the
leader's clock (`withhold::hold_cap`). A command applies in the first
tick that starts at or after its apply point. A majority halted at a
tick that applied no command is logged as `fault.unattributed` and
sets `mfdk_replica_process_fault_unattributed` to 1, and a growing
count of `Commands::reversals` is logged as `fault.reversal` and
exported as `mfdk_replica_void_reversal_total`.

## On a singleton's reducer thread

A singleton opens the record at `fault` in its journal directory,
`MFDK_STORE`, and installs the handler at start, as a replica does. Its
reducer thread, like a replica's, arms a slot and enters each `reduce`
call with the tick boundary it reduces through, the command applied
last before that boundary, and the one command the call applies, and
each `derive` call with the tick, that last command and the commands
the tick applied. Before the first tick the reducer runs
`Reducer::restart` on the replayed journal: it halts on the record by
the rule above, holding back a command `reduce` died on. The
singleton's own leader then decides the fault Void from its report and
journals it ([A singleton's journal](reducer.md#a-singletons-journal)).

The singleton's tick thread runs `process` under the same catch as a
replica's, and its reducer thread plays the decider's part before each
tick:

```text
tick thread                           reducer thread, before each tick
  enter process in the record           faults ring -> Commands::halt
  a panic: halt here -> faults ring     each tick the lane committed ->
lane                                      Commands::processed, and the
  a committed tick -> its index ->        journal thread told to clear
    the reducer thread                    the record once the tick is at
                                          or after its fault
                                        halt intervals -> HaltView
```

The journal thread clears the record once all it was handed before, a Void
on that fault among it, is on disk.

A fatal signal in `process` is recorded with the tick and its commands,
and the restart halts on it by the rule above. The states the timeline
keeps for a tick that applied commands go once the lane committed it.

## The leader's verdict

`decide::on_fault` is the leader's verdict on a command some engine voter
faulted on. It waits until every live engine voter reported it applied
or faulted, or until the caller says the hold cap for its tick passed:

```mermaid
flowchart TD
  r[reports of the live engine voters] --> w{a voter pending, hold cap not passed?}
  w -->|yes| wait[Wait]
  w -->|no| f{any voter faulted?}
  f -->|no| stands[Stands]
  f -->|yes| m{a majority of engine voters faulted, or none applied?}
  m -->|yes| void[Void, by the stage]
  m -->|no| one{one faulted, every other live voter applied?}
  one -->|yes| resync[Resync: it stands, the one resyncs from a donor]
  one -->|no| void
```

The Void names the stage most voters faulted in, the earlier stage on a
tie. A fault is the replica's own report, not a hash verdict: at two
live engines a split of one and one resyncs the engine that faulted,
whichever is the baseline.

`decide::unattributed` gives the tick at which a majority of engine
voters halted with no command applied in it, from the ticks the halted
voters report. There is no command to void for it, and the engines stay
halted until a later command applies.

`Leader::faults` asks `on_fault` about each command the engine voters'
reported faults fall on, with what each voter reports of it
(`Contact::seen`), and appends one `FaultVerdict` entry per command. A
Void carries its apply point A_v, stamped as a restamp is, with the lead
and the extra lead of a decision, one A_v for every Void of a call. It
has an apply deadline like any entry with an apply point: a commit
learned at or after it leaves the Void unresolved, and ticks from A_v
hold it (see [Contact and the fence](contact.md)) until `Leader::decide`
restamps it or lets it stand (see above). `Leader::faults`
returns the tick of `unattributed` as the alarm
`process_fault_unattributed`. `Leader::decide` leaves an entry with a
command a fault falls on to this verdict, whether the leader holds the
command pending or took it out. The entry carries the command's slot,
apply point included. Each replica applies it in log order:

| on this replica the command | voided | stands |
|---|---|---|
| is one its own fault falls on | once each of them is voided: restored, halted until A_v, past it while a Void is held unresolved, and resumed there | diverged: resyncs from a donor |
| is pending | leaves the timeline | diverged if held back past its apply point; else a later fault of `reduce` on it [halts for good](#an-engine-that-faults-alone) |
| lies between two commands of its own fault, or past its state | nothing | nothing |
| was applied | diverged; an on-air reversal counted once a tick from its apply point was processed (`Commands::reversals`) | nothing |

A fault falls on the slots from the first to the last command its tick
applied. A slot in between that the tick did not take holds a command
admission refused or took as a duplicate. A replica whose own fault
spans it leaves it alone, so a fault on every engine voter diverges none
of them and the set keeps its donors. A replica whose own fault does not
span it cannot tell it from a command it applied: it counts a reversal
for each such slot between two commands of another voter's fault, which
it applied and is diverged by anyway.

A voided command is refused with the reason `reduce_fault`,
`derive_fault` or `process_fault` (`Stage::reason`), the same label as
the voided-command count. A replica that already answered the command
and processed past its apply point, as one that retried at a later tick
before the verdict did, does not revise that answer: the client keeps
it.

### An engine that faults alone

The lane hands the decider no tick the reducer halted to decide. It
withholds such a tick itself and tells the decider, whose reports say so:
an engine that is withdrawn has then [the
evidence](commit-and-withhold.md#evidence) of the halted one and
commits again. So a halted engine does not wait for a tick to learn that the
fault is its own. Each turn of its decider without a tick at hand checks:

| the fault | the engine diverges once |
|---|---|
| fell on commands | the verdict that one of them stands applied here |
| falls on no command, so no verdict comes | no later command is due within 2g, every other engine in contact processed past the faulted tick or reports a fault too, at most half of the engines halt on one, another engine commits, and this process committed a tick before the fault or started with a [fault record](#the-fault-record) |

It then logs `replica.diverged` and resyncs as any [diverged
engine](replication.md#an-engine-that-diverged) does: it exits 75 and joins
again with the state of the set. An engine with memory that has yet to take the
set's state has diverged before the fault, and leaves on the same conditions.
The exit waits while another engine is down, joins, replays its log or is
halted without having diverged, and at 2 + W also while the witness is down.
Until then the engine stays halted and unready, and a later command that
applies ends the halt. An engine with memory then lacks the ticks of the halt,
so its state is [in doubt](commit-and-withhold.md#bad-ticks-and-carried-state).

The tick decides whether a fault is shared: engines that fault for one
cause at different ticks each count as alone until the others fault too.

An engine that a crash on no command restarted halts on its fault record
and leaves in the same way. It clears the record first, so the fresh
engine does not halt on it.

A panic does not restart an engine without end. A command that faults
again on the fresh engine has its verdict in the log and gets no second
one, and an engine that panics on no command before it committed a tick
does not leave, unless it started with a fault record. Either stays
halted and unready:

| the fresh engine panics | halted until |
|---|---|
| in `reduce`, on a command that stands | it takes the state of another engine: its own lacks the command, so no later command ends the halt. It diverges, and leaves once more, if an earlier fault of it is voided meanwhile or another command on which its `reduce` failed is let stand |
| in `derive` or `process`, or on no command | a later command applies |

An engine halted on a command that stands does not leave by itself. Its pod is
the one whose `mfdk_replica_withheld_ticks_total` rises with the reason
`halted`. While another engine commits, the output is on air without it.
Replace it then, as [below](#what-ends-a-halt). The set keeps its
signal state and every command. The new engine fails in the same way while the
set's log holds the command and `reduce` still fails on it.

Do not replace the other engines first. A halted engine can lead the set, and
once its log used up its share of the store bound it has to write [the snapshot
it put off](replication.md#an-engine-that-diverged). A new engine that takes
that snapshot is diverged, since the state lacks the command.

Until it is replaced, the halted engine counts as one that has yet to decide.
In a set of three, a command that fails on one of the other two alone is then
voided after the hold cap instead of standing, and the engine that applied it
is diverged.

Such an engine hands no signal state on. Where the function keeps one and no
other engine has a [memory](commit-and-withhold.md#no-engine-with-a-memory)
any more, what follows depends on the halted one:

| the halted engine | the output |
|---|---|
| has no memory: its process started again and no join completed since, as where `reduce` fails in the join's copy too | an engine on which `reduce` does not fail starts from the initial signal state after 1 s; no pod is to be deleted for it |
| has a memory: its process had one when `reduce` failed on the command, which already stood | dark: the other engines wait for its memory |

Where the halted engine is the only one left and the output is dark, wait until
a new engine votes (`mfdk_replica_role` `follower` or `leader`), then delete the
halted engine's pod. Where `reduce` no longer fails, the output comes back with
every command of the log, from the initial signal state. If it stays dark, the
new engine took the diverged snapshot: delete every pod of the set. It then
starts on its default state, without the commands.

The time it may sit in the set is not bounded. Two faults do repeat: one that
comes back after some committed ticks, and a crash.
Each round ends in an exit. The kubelet's restart back-off slows a crash
from the first, and a rejoin once an engine made 10 in 10 minutes. A halted
engine keeps its vote, while one that repeats a round is away for each join
and each back-off, up to five minutes: in a set of three voters the
loss of one more then stops the output, and a roll waits, since its gate
wants every voter in contact.

### What ends a halt

A halted engine of a set is unready, so the release's Service and its route
reach no engine while all are halted. The engines still take commands: send
yours to any engine's pod, through `kubectl port-forward pod/POD 8080`. A
halted singleton is ready and takes commands through the Service. It writes
each output's fill, for `repeat` the last picture: the output's `member` in
`/status` is `withheld`, and `MfdkOutputWithholding` fires after 1 min. An
IS-05 activation counts as a command; it goes to port 8081 of the pod, which
the Service does not have. Update means one to a version that mends the
function, where it [keeps the
output](limits.md#which-updates-keep-the-output).

| halted | what ends it |
|---|---|
| one engine, another commits | its own resync, or, unless `reduce` failed on a command that stands, a later command. If it stays halted: once the cause is gone, delete its pod while every other voter is [ready](runtime.md#an-unready-pod) or diverged, as a diverged engine's resync waits for that. Where the cause is the function's code, update |
| every engine of a set, a later command can end it | send one and delete no pod, then update once the engines are ready. A function that takes no command: delete every pod, and it starts on its default state |
| every engine of a set, halted or diverged, and no command ends it | [delete every pod](limits.md#the-output-stops-or-pauses), which loses the commands |
| a singleton | send a command, or update. A function that takes none: update, or delete the pod. A `persistent` one keeps its fault record after a crash, so there only a command or a new installation ends it |

The [roll gate](../reference/chart.md#roll-gate) refuses the update with
`go at once` while the unready engines leave no majority: all are halted, one of
three is halted and another diverged, or at 2 + W the update changes the witness
too. Where the rows above do not get the engines ready, update with
`mfdk.rollGate.skipOnce` set to the chart version it installs. The pods still
[leave one at a time](departures.md#the-gate), but a replacement that takes
longer to join than the gate waits can cost the set its commands.

At 2 + W the update of a halted engine can interrupt the output. Where the
feature gate `MaxUnavailableStatefulSet` is off, as by default on Kubernetes
1.36, slot 1 is replaced first. With slot 0 halted that is the engine that
commits. Where a later command can end the halt, send it first, and update
once both engines are ready. Where `reduce` failed on a command that stands,
no order is known that avoids the interruption: the output stopped for 3.6 s
in a run, and a function that keeps state started from its initial signal
state. The commands were kept. If the output stays off, the new engine waits
for the memory of the halted one: go on as
[above](#an-engine-that-faults-alone), where the halted engine is the only
one left.

On Kubernetes 1.35 and 1.36 with that feature gate on, a set of any size
replaces no engine while one is halted. Delete the halted engine's pod after
the update; it comes back at the new version, and the roll goes on.
