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

This page describes the panic catch in `reduce` and `derive`, the fault
record, and the leader's verdict as a rule. The replica core does not
call them.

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
catches a panic in `process` and ends the attempt as a fault at that
tick ([Joins](joins.md#the-replay-thread-and-the-hand-off)).

## The fault record

A fault that kills the process, in `reduce`, `derive` or `process`, is
recorded before the process exits, in a file a container restart keeps
(`mfdk_rt::fault::Record`). Each thread that runs the function's code
arms a slot of the record once, and enters each call on it. The caller
takes these steps:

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

The handler writes what the thread a signal arrived on was doing:

```mermaid
flowchart TD
  s[a signal on a thread] --> h{holds a slot?}
  h -->|no| b{the action the signal had before install}
  b -->|a handler| c[it is called, with SIGABRT at its action from before install: in a Rust main, std's names the thread whose stack overflowed]
  c -->|returns| a[this handler is set again]
  b -->|ignored, and a process sent the signal| i[ignored]
  b -->|the default, or ignored but raised by the kernel| d[the default action]
  h -->|yes| e{a call entered?}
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

A fault of no call never replaces a call's fault: one an earlier run
left, one this run wrote until `Record::clear`, or one being written at
the same time. A replica halted at a call's tick that then faults in the
runtime's own code still halts there on restart.

A SIGSEGV the kernel raised for an access in the guard page below the
thread's stack is recorded as a stack overflow, and the handler also
writes one line to stderr, such as `mfdk: stack overflow in process`. A
SIGSEGV a process sent, with `kill`, `raise` or a queued signal, is a
signal like any other, whatever its address field holds. The process
then dies of the signal with its default action. On a thread that holds
a slot the handler replaces Rust's own stack-overflow message.

A record holds the cause (a panic, a signal by number, or a stack
overflow) and the call, if one was entered: the stage, the tick, the
last command applied before the tick, and the commands applied in it,
the first 64 by id and their count. The write is one `pwritev` and one
`ftruncate`, with no lock and no allocation; a call's write waits only
for a write of no call under way, and lands after it. A thread holds one
slot; arming a second one fails. A record that is empty, cut short or
fails its checksum reads as none.

`Recorded::halts` gives the tick a replica restarting with a record
halts at: the faulted call's tick, when the command its restored state
applied last is the one the call names. A fault of no call halts
nothing. `Record::clear` empties the record.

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
voters report. There is no command to void for it.
