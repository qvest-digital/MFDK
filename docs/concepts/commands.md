# Commands in the log

A client sends a command to one replica of a function. The command
reaches every replica through the log and takes effect on each of them at
the same instant, its apply point. This page follows one command from
receipt to its effect.

## Life cycle

```mermaid
stateDiagram-v2
    [*] --> Received: request at one replica
    Received --> Refused: over 64 KiB (413), digest not enabled (409), schedule full (429)
    Received --> Refused: keyed, received over 14 min before E (idempotency_expired)
    Received --> Stamped: the leader gives it an apply point
    Stamped --> Committed: a majority stores its entry
    Committed --> Rejected: duplicate key, other payload, schedule full
    Committed --> Duplicate: same key, same payload
    Committed --> Pending: admitted
    Pending --> Applied: the apply deadline passes the apply point
    Pending --> Failed: reduce rejects it
    Pending --> Cancelled: a cancel stands
    Pending --> Voided: too late, superseded, or a fault
    Applied --> Voided: most engines fault on it
    Duplicate --> [*]: answers with the first record
    Rejected --> [*]
    Refused --> [*]
    Applied --> [*]
    Failed --> [*]
    Cancelled --> [*]
    Voided --> [*]
```

## Receipt

The receiving replica turns the request into an envelope
(`entry::Envelope::receive`):

- A relative time becomes absolute here, from the replica's TAI clock at
  receipt. No other replica converts it again.
- The command's name and digest are fields of their own, beside the
  argument bytes, so a replica sees which command an envelope holds
  without decoding the arguments.
- A request with an idempotency key gets a dedup key: issuer, subject,
  the client's key, and a SHA-256 over the request as sent, with a
  relative time unconverted. A resend through another replica, later,
  has the same key.
- An envelope larger than 64 KiB is refused.
- A command whose digest is not enabled in the replica's log is refused
  `command_unavailable` before it goes on.

The replica hands the envelope to the leader: to its own leader's
queue, or over the wire to the leader it knows, on the control
connection.
The command prompts a leader turn within 100 ms. If the leader can
[stamp commands](commit-and-withhold.md#the-leaders-turn), it stamps or refuses the
command and answers before writing the entry; a singleton answers once
the entry [is on disk](reducer.md#what-a-singletons-answer-promises). A replica
that does not lead answers that it took nothing. A leader drops queued commands
on losing leadership and discards unstamped commands near their deadline.

The receiving replica allows 2 s from receipt for both the stamp and
its own admission of the entry. On timeout it returns HTTP 503
`not_applied`. Retry with the same payload and `Idempotency-Key`.

```text
receiving replica                leader
  envelope, digest enabled?  -->   queue -> turn: stamp or refuse
  stamp or refusal           <--   answered, then the entry is written
  the entry commits; this replica's admission answers it
```

Every replica records each command admission took from its own log and
timeline: its stamp, restamps and what became of it. A keyed command's
record is part of its dedup record, kept with its key and in every
snapshot, so a replica that starts from one answers for it too. Its
fate counts as the largest one, a refusal code of 24 bytes, so every
engine retires keys at the same entry; a longer code is kept as
`failed`. A keyless command's record is the replica's own, in no
snapshot. It stays while the command is pending, then until the floor is
15 minutes past where the command ended, and past 384 KiB the oldest
that ended go first. A replica that loads one makes the record of each keyless
command pending in it from the command, with its restamps; a record it
already had keeps its lead and lateness, else they read 0. It drops the
record of one that ended in between, since the snapshot does not say
how. The [command
HTTP API](../reference/http-api.md) of any replica serves it once that
replica applied the entry, answers a resend under the same key with it,
and follows a command to its fate until its apply point, moved by each
restamp, lies 2 s behind. The records of
[IS-12 writes](nmos.md#is-12-writes) are kept apart, the last 1024, and
retire none of these.

## Stamping

The leader stamps each envelope (`stamp::Lead`). Times are TAI ns on the
grid of the reference rate, one index per tick: the domain's `rate / block`.
Every conversion goes through libmxl's index math.

```text
E  most advanced processed end of the counted engines, the leader included,
   whose clock is verified and not judged out, aged on the leader's clock;
   the leader's own too while there is none, or once it built its state
   while none of them has;
   while the leader's own counts, at least the most advanced clock of
   those engines less M, but at most one lead cap past that processed end;
   while a fault halts all of them, their clocks less M stand for the ends
P  = max(E + lead, on the grid, every floor the log recorded or a voter reported)
A  = P + build time of the slowest engine, on the grid
     or the requested instant, on the grid, when it is not earlier;
     an immediate command's no earlier than the immediate one before it
```

- M is the margin in force. A tick that is due now ends M ago, so E does
  not age by up to a tick between two processed ends. It is due first on
  the most advanced clock, which the leader measures as it does for the
  [clock guard](verification.md#the-clock-guard), and counts at most 2g
  ahead of its own. So a command has the whole lead to reach every engine.
  The cap holds E near the processed ends where they stand still, since a
  timeline keeps what E passed.
- Engines a fault [halted](faults.md#halting-on-a-fault) process no tick,
  and one that restarted on it has no processed end. While every counted
  engine that processed a tick or restarted on a fault is halted, E follows
  their clocks alone, also where the leader's own does not count, so the
  command that ends the halt is stamped ahead however long it lasted. Their
  reducers still take out what E passes.
- P only grows, across leaders too: a new leader whose E is behind
  stamps at the highest floor it knows.
- A leader whose clock is ahead by more than the lead allows gets the
  commands it stamps late itself: once one stands, applied by the others,
  its state has diverged, so it
  [hands the lead over by silence](replication.md) and resyncs once a
  donor commits.
- The leader refuses before ordering, by the command's declared timing:

  | Request | Outcome |
  | --- | --- |
  | immediate | the earliest instant, but no earlier than the immediate command before it |
  | an instant at or after the earliest | that instant, on the grid |
  | an instant before the earliest, `late: earliest` | the earliest, with `late_by`, how late it is |
  | an instant before the earliest, `late: reject` | refused `too_soon`, naming the earliest |
  | an instant further past P than `timing.max_ahead_ms` | refused `too_far_ahead` |
  | an apply point past the request's `expires` | refused `expired` |

  A relative request reaches the leader as an absolute one.
- E and the lead are in ns, and only P is moved to the grid, so an
  immediate command waits for the grid once. The lead rises at once when
  the 0.01 % quantile of the slack replicas report falls below 2 ms, and
  falls by up to one tick a minute after ten minutes with room. Two
  seconds after the worst stall in ten minutes the lead goes back to what
  the other stalls need; slack short of the least lead that is reported
  within 1 s counts as one stall. The lead is
  capped at the larger of 50 ms and one tick over its minimum. While
  capped, commands take 64 ms more, and the replica whose slack holds the
  lead there is named. A new term clears the slack history and keeps the
  lead, but takes back a rise that one stall made less than 2 s before.
- The immediate commands of the function apply in the order the leader
  accepted them, across leaders too: where the lead or the build time
  fell since the one before, the next one applies with it and after it.
  A late one that a [decision](commit-and-withhold.md#decisions) moves
  applies after those accepted before the decision and before those
  accepted after it. A command for an instant applies at that instant, or
  at the earliest, whatever was accepted before it.

Stamped envelopes go into one entry (`entry::Batch`). The entry closes
before the next envelope would take it past 128 KiB, which keeps every
entry below the bytes one append carries.

## Admission

Every replica runs admission on each committed entry, in log order
(`admission::Admission`). It reads only the log, so all replicas decide
alike.

| Check | Outcome |
| --- | --- |
| The entry's floor or E is above the highest recorded | the highest rises to it |
| Digest not enabled | internal error, exit 70: the receiving replica refuses it first |
| Dedup key seen, same payload | duplicate: answers with the first record |
| Dedup key seen, other payload | rejected: `idempotency_mismatch` |
| A lock holds a key it sets, and it is no preempt | rejected: `locked`, naming the command holding the lock and its apply point |
| Pending commands past 256 KiB with their slots and locks | rejected: `schedule_full` |
| Otherwise | admitted |

- A dedup record is kept until the floor is 15 minutes past its
  command's apply point, or past the cancel or void that took the command
  out. The records take at most 384 KiB with their keys, the oldest by
  that count retiring first. After its command a record is so kept for
  `min(15 min, B / (record bytes x record rate))`, where B is the 384 KiB
  less the records of the pending commands, about 170 KiB with a full
  set. Floor time: a command scheduled far ahead retires nothing by its
  apply point.
- A command scheduled far ahead keeps its record, keyed or not, however
  full the history is. The 256 KiB of the pending set bound how many
  there are: past it a command is refused `schedule_full`. The records of
  a full set fit in the 384 KiB.
- A command is pending from its admission until the highest E the log
  recorded passes its apply point, whether it was stamped at the floor
  or ahead of it. The leader refuses one that would not fit before it
  orders it (`Admission::has_room`), counting the commands the E of the
  entry it builds passes as released, so a full set drains as E
  advances.
- A replica's timeline also holds the commands E passed until its own
  engine takes them out. While the engine lags E by at most one lead,
  those are at most one more pending set: every command admitted since
  then applies at least a lead later. The MFDK's part of a snapshot is
  then within its 1 MiB:

  | Part | Bytes |
  | --- | --- |
  | dedup records | 384 KiB |
  | pending commands | 256 KiB |
  | commands E passed, not yet taken out | 256 KiB |
  | [IS-12](nmos.md#is-12-writes) values and counter resets | 32 KiB |
  | enabled set, counters, framing | 96 KiB |

  Each further lead of lag allows one more set. Past the store bound the
  store refuses the write with `store_full`, the replica exits 70 and
  rejoins fresh.
- A keyed command received more than 14 minutes before E is refused
  with `idempotency_expired` before it is ordered (`admission::too_old`).
  An envelope that keeps its first receipt is therefore never ordered
  more than 14 minutes after it. A client resend after the record
  retired is a new receipt and is admitted again.
- A rejection is a fact of the log: every replica records the same one.

## Cancel and locks

A cancel is a command of the framework, `mfdk.cancel`, whose arguments
are its target's id. The leader refuses one whose arguments are not an
id (`malformed`), and stamps the others at the earliest instant, also
when the pending set is full, since a cancel frees room. Admission
claims the target in log order when it is still pending and applies
after the cancel, and refuses the cancel `too_late` otherwise. The
claimed target keeps its place in the pending set and its lock until
an entry's E passes the cancel's slot, which releases both. A cancel
that is dropped before then gives up its claim.

A cancel changes nothing before its target applies. So one that commits
late is never moved to a later apply point, nor refused for being late,
also where it asks to be with `late: reject`. While it is unresolved,
each engine that committed it holds the target back, also past the
target's apply point. The leader decides it by its own state:

```text
target still pending  -> the cancel stands, at once:
                         cancel applied, target cancelled
target gone, applied or taken out by another cancel
                      -> once every engine processed past the cancel:
                         cancel refused too_late, nothing else changes
some engine took the cancel in time
                      -> the cancel stands
```

An engine whose state went the other way diverges: one that applied the
target of a cancel that stands, and one that held a target back past its
apply point that a refused cancel no longer claims. The leader's own
state agrees with its decision, unless another engine took the cancel in
time after the leader applied the target.

A late target whose cancel is pending waits for the cancel: the leader
decides the target only once the cancel took it out or was refused, so
no engine takes out a command that a decision then moves.

Voters that hold a cancel unresolved do not commit a tick as alike,
since one of them may have applied the target.

A command declared `lock: scheduled` and requested for an instant locks
the keys it sets from its admission. Admission refuses every other
command setting an overlapping key, two keys overlapping when one is
the other or a prefix of it by whole segments, unless the command is a
preempt.

```mermaid
stateDiagram-v2
    [*] --> Held: scheduled command admitted
    Held --> Held: a restamp moves it, before the decision's own floor passes it
    Held --> [*]: an entry whose floor P passes the apply point
    Held --> [*]: an entry whose E passes its cancel
    Held --> [*]: the command voided
```

Once E passes the cancel, a replacement can apply before the target's
time. Until then a command on the target's keys is refused `locked`,
though the cancel was answered 200: send it again. No decision restores a
released lock.

If the floor has passed a late scheduled command with a lock and
no voter applied it, the leader voids it with `activation_late`.

## Enabling commands

The leader proposes an `EnableCommands` entry for new digests announced
by every engine voter and every learner in the current configuration.
It counts a voter as an engine until a report identifies it as a
witness. A missing Hello counts as an empty digest list. The witness
also announces an empty list, so it can delay enablement after a
leader restart until its role report arrives.

The receiving replica returns 409 `command_unavailable` until it
applies the entry enabling the digest, even if all required announcements
have arrived. An enabled digest stays enabled.

A build that lacks an enabled digest cannot apply the log and exits 78:
at start over the stored log, and before it stores an entry that enables
or uses the digest (`store::Store::guard`).

## The timeline

Admitted commands wait in the timeline (`timeline::Commands`), ordered by
apply point, then log index, then position in the entry. At a tick
boundary `Commands::take` takes out what the boundary has passed for
the caller to reduce, and `Commands::record` records the function's
state the caller returns. A snapshot taken in between holds the
commands taken as pending, with the state from before them, so a
snapshot always holds the function's state and the commands still to
apply to it at the same boundary. A command scheduled an hour ahead
holds back nothing stamped after it. A command of an entry the replica
holds unresolved stays until the leader's decision on it, described in
[Commit and withhold](commit-and-withhold.md).

## Applying

At its turn a command goes to the function's reducer through the entry
point `#[mfdk::function]` emits (`EntryPoints::run_reduce`), with an
`ApplyCtx` as its only source of time: `apply_at()`, `requested_at()`,
`config()`, and per clock domain `index(D)`, the first grain the command
affects, and `samples(D, ms)`. `mfdk::apply` runs it on a copy of the
state, so every replica records the same effect:

| `reduce` returns | The copy | Effect | State |
| --- | --- | --- | --- |
| `Err(Reject)` | - | failed, with the reject's code | kept |
| `Ok(())` | equals the state | unchanged | kept |
| `Ok(())` | is not a value of the state type: an integer past its range, a string or list past its `max_len` | failed, `state_invalid` | kept |
| `Ok(())` | encodes above the bound | failed, `state_too_large` | kept |
| `Ok(())` | otherwise | applied | the copy |

`Component::derive` turns the state and the configuration into the
parameters each tick reads. What both do is the function's own.

## The store

A snapshot comes due after 6 MiB or 4096 entries of log since the last
one. Up to 6 MiB it is put off while a decision contradicted the state or
a command is held back. The log keeps 8 entries below it. See
[Replication](replication.md).
