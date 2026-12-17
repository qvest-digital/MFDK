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

## Stamping

The leader stamps each envelope (`stamp::Lead`). Times are TAI ns on the
grid of the reference rate, and every conversion goes through libmxl's
index math.

```text
E  most advanced processed end of a counted engine, aged on the leader's clock
P  = max(E on the grid + lead, every floor the log recorded or a voter reported)
A  = P + build time of the slowest engine, on the grid
     or the requested instant, on the grid, when it is not earlier
```

- P only grows, across leaders too: a new leader whose E is behind
  stamps at the highest floor it knows.
- A request for an instant before the earliest one gets the earliest,
  with how late it is.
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
| The entry's floor is above the highest recorded | the highest floor rises to it |
| Digest not enabled | internal error, exit 70: the receiving replica refuses it first |
| Dedup key seen, same payload | duplicate: answers with the first record |
| Dedup key seen, other payload | rejected: `idempotency_mismatch` |
| Apply point ahead of the floor, 4096 already scheduled | rejected: `schedule_full` |
| Otherwise | admitted |

- A dedup record is kept for 15 minutes of floor time, at most 100 000
  of them, the oldest retiring first. Floor time, not apply points: a
  command scheduled far ahead retires nothing.
- A keyed command received more than 14 minutes before E is refused
  with `idempotency_expired` before it is ordered (`admission::too_old`),
  so no resend commits after the record of its first copy retired.
- A rejection is a fact of the log: every replica records the same one.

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
apply point, then log index, then position in the entry. The replica
takes out what its apply deadline has passed. A command scheduled an hour
ahead holds back nothing stamped after it.

## The store

A snapshot comes due after 6 MiB or 4096 entries of log since the last
one. The log keeps 8 entries below it. See
[Replication](replication.md).
