# The live reducer

An engine of a lockstep or 2 + W set runs one reducer thread. It is the
only thread that runs `reduce` and `derive` on the engine's live state,
and the only producer of the params its tick thread reads
(`mfdk_runtime::reducer`).

## From the log to the params ring

```text
log apply (control runtime)
  admission: each admitted command filed in the command timeline
  under (apply point, log index, position in entry)
        |
        v
reducer thread, once per tick k, at T(k) - (w + 2g)
  locked:   Commands::take(T(k)): every command applying at or before
            T(k), in apply order, but those of held entries
  unlocked: each command: its arguments decoded with the declared type
            (from_args), applied on a copy of the state (apply), bound
            by the state's maxBytes
  locked:   Commands::record: the state at T(k)
  unlocked: derive, if the state changed or was loaded, or a halt
            ended
  push Slot { from: k, params } ----params ring----> tick thread:
  cover tick k                                        take(k) at k
                                                      process
        ^
        | replaced params return on the return ring, freed here
```

`T(k)` is the start of tick k. A tick runs only with params that cover
it; params missing at its due time withhold it with reason
`preparation`, and it is computed once they arrive. A slot without
params halts: each tick it covers is withheld with reason `halted` and
not processed, until a slot with params.

The command timeline is locked only to take the commands out and to
record the state they lead to, never while `reduce` or `derive` runs, so
the log's apply, snapshots, the leader and the fence's decider never
wait on the function's code. A snapshot taken in between holds the
commands taken as pending, with the state from before them.

## When a tick is reduced

The reducer reduces tick k at its apply deadline for `T(k)`, `w + 2g`
before it on the contact core's timing, or once `T(k)` lies within the
1 s arming window of the params ring, whichever is later. Its params
then go on the ring at once.

At that deadline the entries that apply at or before `T(k)` are final
on this engine. The contact core records for each entry whether its
commit was known before the entry's apply deadline. The reducer holds
back the commands of two kinds of entry:

| entry | held until |
| --- | --- |
| unresolved: its commit was known only after its apply deadline | the leader decides it: a restamp moves its commands to the new apply point, a void removes them |
| committed after the reducer read the contact core | the leader decides it: the contact core holds it unresolved |

The log's apply files an entry in the command timeline before it tells
the contact core of the commit, so an entry the reducer reads as
committed is always filed.

The order is apply point, then log index, then position in the entry,
whatever order the log holds the entries in.

## Replaying the log at a start

An engine that starts learns every command committed before from its
log or from a peer, past its apply deadline, so it can hold one
unresolved. Until its log is applied through the newest commit it knows,
every past entry its store kept and every entry it holds unresolved, and
no command it knows is held back, the reducer takes nothing and pushes
tick k a slot without params: the engine withholds the tick, and its
state stays where it started. It then takes all of them at once, in apply
order. A state reduced past a held command's apply point would lack it,
and the engine would diverge once the leader decided that the command
stands. The check ends at the first tick it lets through: a command held
back after that follows the table above.

A held command that a pending cancel takes out first does not count, once
that cancel itself is not held. The leader decides such a command only
after its own reducer took the cancel, so a reducer that waited for the
decision first would never go on. The cancel's own decision waits for
nothing: it stands while its target is pending. The state is the same
either way, as the cancel removes the command before it applies.

The leader restamps or voids a command no engine applied only once every
engine it hears reports that it processed past it. A withheld tick is not
processed, so once the known commits are applied the reducer reports the
present time as processed while it waits: what applies up to then and is
not held is taken once it goes on. Without that report the leader would
wait for the engine and the engine for the leader. Made earlier, the
report would leave the commands of a kept log unresolved, and the leader
would decide again what the set applied before the restart.

Until its first tick is processed, an engine that waited does not count
as committing, so no engine leaves on the strength of it, and a verdict on
a [fault](faults.md) does not take it as having applied the command.

## Restore

The live state starts from the function state the store's newest
snapshot recorded, or from `Default` when the store holds none. The
snapshot also holds the commands still pending at its boundary, so the
reducer applies each command once. A stored state that does not decode
refuses the start, exit 78.

The reducer constructs `Default` once, before the lane's start tick is
chosen, and holds that state for its life: a state loaded from an empty
product, at the start or on a reset, is a copy of it, so a reset never
constructs one on a running lane. A large `Default` state takes its
memory once more.
Unless the [fault record](faults.md#the-fault-record) holds a fault,
the start thread derives the loaded state's params before choosing the
first tick. That tick takes them unless a command, reset or restore
changed the state. With a fault on file, the reducer checks for a halt
before deriving again.

A snapshot install on a running engine, and the restore after a fault
Void, replace the timeline's state and pending commands. The reducer
then loads that state and reduces it again one tick boundary at a time,
each at which a command or a Void applies, up to the tick it was
reducing, which it takes again. Of the entries a snapshot holds it holds
back only those the snapshot's replica held back, also where it read the
contact core before the install. A fault at a tick in between then falls
on the commands of that tick alone. A tick that starts before the
boundary of the state it loaded gets no params and is withheld. After a
fault Void the timeline halts every tick up to the Void's apply point
A_v, so the params derived from the restored state take over at A_v's
tick.

```text
state replaced (Commands::resets changed)
  load Commands::product
  for each tick boundary b before the tick, at which something applies:
    Commands::take(b), reduce, Commands::record
  Commands::last(), then take, reduce and record the tick
```

A replica that restarts with a fault record runs the same reset up to
the tick boundary before the faulted tick before its first step, and
halts there when the state is the one the fault was raised on
([Common-mode faults](faults.md)). The reducer thread enters each
`reduce` and `derive` call in the record itself. Before each tick the
reducer hands the tick thread the command applied last and the commands
the tick applies, for the fault record.

## Restart empty

A group a restart empty formed starts at the start tick i its `Restart`
entry names: the first tick that starts at or after the entry's apply
point, the same tick on every engine. The reducer reads the entry from
the timeline at each step k:

```text
Restart known, k < i:          a slot without params: k is withheld
k = i:                         the params derived at i; on a class-3
                               replica a Default signal state, touched
                               once, offered for i
known first at a step k > i:   nothing reset: the params as at any step
```

At i the tick thread takes the params and swaps the offered state in,
whether the replica was built or not, marks it built, and closes the
hand-off slot, which ends a replay in flight
([joins](joins.md#in-the-runtime)). Every engine that reset at i runs
from the same state. The tick thread never runs a tick before its params
cover it, so an engine whose reducer knew the entry by its step for i
resets at i, never in the past. One whose reducer stepped i first resets
nothing: its params are the set's from its next step, and a class-3
replica stays unbuilt and joins by a core from an engine that reset at
i. A late [class-1](joins.md#join-classes) replica runs on the instance's params, which after a
restart empty are the others' up to the first command's tick: the
leader stamps no command before i while the entry is pending.

## What other threads read

- `Commands::product`: the tick boundary the live state is recorded
  at, and the state there.
- The fence's decider records each tick it is handed that is not halted
  as processed (`Commands::processed`). The state from before a tick
  that applied commands is kept until then, for a fault verdict.

## Faults

A fault in `reduce` leaves the state before the command and holds the
command back; processing halts at the tick. A fault in `derive`, also
on the state restored at start, halts processing at the tick without an
exit. Every tick the timeline halts gets a slot without params, so the
tick thread withholds it and does not process it, until a later tick
that applies a command derives again. See
[Common-mode faults](faults.md).

A command whose arguments do not decode as its declared type changes
nothing and is recorded failed, `args_invalid`, on every replica, as is
a command `reduce` refuses, with its code. One whose apply point lies
past its `expires` leaves without applying, recorded `expired`.

## A singleton's journal

A singleton is its own leader in a log of one. Commands take the replicated
path with no quorum: the leader stamps each against a contact core of one
engine, and the entry is appended to a file before it applies.

```text
command -> leader stamps -> append + fdatasync -> apply to the timeline
input observation -----------^                        |
                                          reducer reduces through the tick
```

- The journal, `MFDK_STORE/journal`, holds one frame per entry: its index,
  the entry and a check. An append returns once `fdatasync` returned, and
  a command is answered after that.
- The directory carries its format in `format`,
  `mfdk-singleton-journal 1`, written when the first start finds no
  journal. A start that finds another format, or a journal without one,
  exits 78: a build reads only its own.
- A start replays the snapshot, `journal.snapshot`, then the entries above
  it. A frame cut short or failing its check at the end is a torn write
  and is cut off; one before the end is damage to entries already
  answered, and the start fails. The journal carries the instance's
  config hash in `MFDK_STORE/config`; a journal of another hash is
  refused, exit 78.
- At 4096 entries or 6 MiB above the snapshot, the state is written to a
  new snapshot, synced and renamed over the old one. Only then is the
  journal cut back to the entries from the oldest command whose tick is
  not processed (`Commands::unprocessed`), written to `journal.tmp`,
  synced and renamed over it, or emptied when there is none: a fault Void
  on such a command still finds its entry. Replay skips entries at or
  below the snapshot, so a crash between the two renames replays each
  entry once.
- A fault in `reduce` or `derive` falls on a command. The singleton decides
  the fault Void from its own report, as a lockstep leader does, and
  journals it; replay applies the Void and does not fault on the command
  again.
- A fatal signal in `reduce`, `derive` or `process` is written to the
  fault record,
  `MFDK_STORE/fault`, before the process dies. A restart halts on it
  before the first tick, and the singleton journals the Void as above
  ([Common-mode faults](faults.md#on-a-singletons-reducer-thread)).
- The stamp lead is the contact core's `c + M`, with no window, skew or
  hold, since no peer is waited for.
- The leader takes its first turn once the lane is built. A command
  posted in the start hold waits for it, and the API answers it
  `not_applied` 2 s after receipt. A turn drops each command received
  more than 2 s less 62 ms before, as a replica's leader does, so a
  command answered `not_applied` does not commit.

The directory is the pod's `emptyDir` on disk, or the claim of a
`persistent` profile. An `emptyDir` lives as long as the pod: a container
restart replays the journal, a pod replacement starts empty.
