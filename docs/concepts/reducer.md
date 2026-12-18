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
  Commands::advance(T(k)): every command applying at or before T(k),
    in apply order, but those of held entries
  each command: its arguments decoded with the declared type
    (from_args), applied on a copy of the state (apply), bound by
    the state's maxBytes
  derive, if a command changed the state
  push Slot { from: k, params } ----params ring----> tick thread:
  cover tick k                                        take(k) at k
  Horizon: reduced through T(k)                       process
        ^
        | replaced params return on the return ring, freed here
```

`T(k)` is the start of tick k. A tick runs only with params that cover
it; params missing at its due time withhold it with reason
`preparation`, and it is computed once they arrive.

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
| committed after the reducer read the contact core | the next tick, when the contact core holds it unresolved |

The order is apply point, then log index, then position in the entry,
whatever order the log holds the entries in.

## Restore

The live state starts from the function state the store's newest
snapshot recorded, or from `Default` when the store holds none. The
snapshot also holds the commands still pending at its boundary, so the
reducer applies each command once. A stored state that does not decode
refuses the start, exit 78.

## What other threads read

- `Horizon::through`: the start, TAI ns, of the newest tick the live
  state is reduced through, read without a lock.
- The fence's decider records each tick it is handed that is not halted
  as processed (`Commands::processed`). The state from before a tick
  that applied commands is kept until then, for a fault verdict.

## Faults

A fault in `reduce` leaves the state before the command and holds the
command back; processing halts at the tick. A fault in `derive` halts
processing at the tick, and no params are pushed for it. See
[Common-mode faults](faults.md).

## Not done yet

- The lane's schedule does not follow timing entries; the contact
  core's timing does, and so does each later apply deadline.
- A singleton has no log yet: it runs every tick with the params of the
  default state.
- After a fault Void the reducer does not reload the state the command
  timeline restores.
