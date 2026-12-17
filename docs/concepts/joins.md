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

The diagram leaves out two calls this crate does not make itself:
`Store::bind_config` at start, and `Contact::restore` after the install
or the load. `restore` merges, so its result does not depend on whether
entries above `n` reached the core before it.

## What a snapshot carries

`Commands`, the replicated state of the command log, encodes as one
snapshot:

```text
SNAPSHOT_FORMAT | config hash | admission | pending commands |
boundary | function state | restamps | diverged | observations
```

- **Format.** A build reads and writes one snapshot format. A snapshot
  of another is refused, exit 78.
- **Config hash.** The hash of the booking's `breaking` values, its mode
  and its family member names. A replica of another config hash refuses
  the snapshot before it writes anything, exit 78. `Store::bind_config`
  binds a store to the config hash on its first call, and refuses
  another hash with exit 78, leaving the store as it is.
- **Observations.** The timings from each apply point, input liveness,
  history and flow, the clock verdicts and the committed rank orders.
  The rank order in force at the snapshot's boundary and every later one
  stay; older ones are dropped with the boundary.

## Membership

A set grows and shrinks by two voters at a time, so its count stays odd,
up to the member cap. openraft moves through a joint configuration, and
the contact core counts both halves meanwhile.
`membership::next` names the next set.

```text
3 --(two learners caught up)--> joint(3, 5) --> 5
5 --(two voters leaving)------> joint(5, 3) --> 3
```

A learner is promoted only once the set's first timing entry committed,
once its log holds the leader's commit index, and while it reports the
leader's config hash.

## The contact core after an install

The contact core judges each entry it knows: awaited, held in time or
unresolved. Entries at or below a snapshot never commit in the joiner's
log, since the snapshot replaces them. On `Change::Installed(n)` the core
drops every entry at or below `n`: none is listed, awaited or unresolved
any more, and none degrades a later tick. What still applies is the
snapshot's pending set. The snapshot replaces the function state, so a
replica that diverged no longer is; it stays withdrawn until it resumes.
Two things are the caller's. A snapshot carries no signal state, so a
function that keeps one reports its state not built until that state
is handed over. And a unit that began before the install holds samples
computed under the old state, so the caller records no such unit: its
hash would diverge the replica again. The core then takes the
snapshot's timings and rank orders with `Contact::restore`; the entries
that committed them lie below the snapshot. A rank order taken so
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

A replica in shadow computes and hashes every tick and commits none:
`withhold::step` withholds each, so its peers commit through on that.
Its own resume does not wait for those ticks. The first unit that
started at or after the first tick it reported in shadow, and whose hash
equals a committed one, resumes it and ends shadow, and so does a rank
order learned in time that names it first (`Contact::set_shadow`). A
unit that started earlier, such as an audio page the joiner entered
midway, holds samples it did not compute, so it waits.
