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
    Duplicate --> [*]: answers with the first record
    Rejected --> [*]
    Refused --> [*]
    Applied --> [*]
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
connection, when that leader speaks wire version 2 or later. The
leader's next turn, started by the command's arrival and at most 100 ms
away, stamps or refuses it, and the answer goes back to the receiving
replica before the entry is written. A replica that does not lead
answers that it took nothing. A leader that stops leading drops what
it queued, and so does one whose turn comes 2 s after a command's
receipt. The receiving replica answers `not_applied` once 2 s from
receipt passed without a stamp and its own admission of the entry.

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
`failed`. A keyless command's record is the replica's own, kept as
long, 15 minutes behind the floor and within 384 KiB, and a replica
that starts from a snapshot holds none from before it until a cancel
takes the command out. The [command
HTTP API](../reference/http-api.md) of any replica serves it once that
replica applied the entry, answers a resend under the same key with it,
and follows a command to its fate until its apply point, moved by each
restamp, lies 2 s behind.

## Stamping

The leader stamps each envelope (`stamp::Lead`). Times are TAI ns on the
grid of the reference rate, and every conversion goes through libmxl's
index math.

```text
E  most advanced processed end of the leader and of each counted engine
   whose clock is verified and not judged out, aged on the leader's clock
P  = max(E on the grid + lead, every floor the log recorded or a voter reported)
A  = P + build time of the slowest engine, on the grid
     or the requested instant, on the grid, when it is not earlier
```

- P only grows, across leaders too: a new leader whose E is behind
  stamps at the highest floor it knows.
- The leader refuses before ordering, by the command's declared timing:

  | Request | Outcome |
  | --- | --- |
  | immediate | the earliest instant |
  | an instant at or after the earliest | that instant, on the grid |
  | an instant before the earliest, `late: earliest` | the earliest, with `late_by`, how late it is |
  | an instant before the earliest, `late: reject` | refused `too_soon`, naming the earliest |
  | an instant further past P than `timing.max_ahead_ms` | refused `too_far_ahead` |
  | an apply point past the request's `expires` | refused `expired` |

  A relative request reaches the leader as an absolute one.
- The lead is whole ticks. It rises at once when the 0.01 % quantile of
  the slack replicas report falls below 2 ms, and falls by one tick a
  minute after ten minutes with room. It is capped at 50 ms or one tick
  over its minimum. While capped, commands take 64 ms more, and the
  replica whose slack holds the lead there is named. A new term clears
  the slack history and keeps the lead.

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

- A dedup record is kept for 15 minutes of floor time, and the records
  take at most 384 KiB with their keys, the oldest retiring first. A
  record is so kept for `min(15 min, 384 KiB / (record bytes x record
  rate))`. Floor time, not apply points: a command scheduled far ahead
  retires nothing.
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
  | enabled set, counters, framing | 128 KiB |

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
an entry's E passes the cancel's slot; a decision on the cancel moves
the claim, and a void drops it. E passing the cancel releases the
target and its lock, so a command replacing the target before the
target's time is admitted at once. A late cancel is decided only after
E passed it, so admission keeps the target it released, with its bytes,
until E passes the target too. A decision that restamps the cancel
before the target claims it again; one that restamps it to or past the
target, or voids it, voids the target `activation_late`, whether or not
a command was admitted on its keys since: it does not apply, under that
outcome rather than `cancelled`. No replica applies a target while its
cancel is held unresolved, so every replica agrees that it never
applied, or it resyncs: a replica that took the target before the
cancel committed diverges.

The cancel then waits in the timeline at its own apply point, like any
command. When the timeline reaches it, it removes its target if the
target applies after it, and the target's outcome is `cancelled`;
otherwise the target applied first and the cancel is `too_late`. A
cancel committed past its apply point is held unresolved and decided
like any late command:

```text
cancel at C, target at A, C < A
  held in time           --> at C: the target is removed, cancelled
  late, some voter
  applied it in time     --> stands: a replica that held it past C
                             diverges, as for any command
  late, none applied it  --> restamped to C' > C
                             C' < A: the target is removed, cancelled
                             C' >= A: the target applied, too_late
```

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
    Held --> Released: an entry whose E passes its cancel
    Released --> Held: the cancel restamped to or past it, or voided
    Released --> [*]: an entry whose E passes it
    Held --> [*]: the command voided
```

From the release on, every new command applies after the locked one.
A locked command that turns out late after its release is voided
`activation_late` and never restamped: a command admitted since may set
what it sets.

## Enabling commands

A command's digest is enabled by an entry of its own once every engine
voter and learner of the current configuration announces it
(`admission::to_enable`). The witness is left out. Until then a request
for the command is refused with 409 `command_unavailable`
(`Admission::is_enabled`). An enabled digest stays enabled.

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
one. The log keeps 8 entries below it. See
[Replication](replication.md).
