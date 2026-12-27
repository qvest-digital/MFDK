# Change classes

Every parameter declares what an instance needs to take a new value of it,
with `#[mfdk(change = ..)]`. The class decides which digest the value
enters, and the digest decides which replicas may run side by side.

```mermaid
flowchart TD
  v["a parameter value changes"] --> c{"change class"}
  c -- roll --> r["rolling restart<br/>compatibility key and config hash kept:<br/>old and new replicas run as peers"]
  c -- key --> s{"keeps state?"}
  s -- no --> k["roll to a new compatibility key:<br/>replicas of the old and the new key<br/>do not run as peers"]
  s -- yes --> b
  c -- breaking --> b["fresh install:<br/>the output stops,<br/>commands are lost"]
```

| Class | Enters | A running set |
|---|---|---|
| `roll` | neither digest | restarts replica by replica; old and new values run as peers |
| `key` | the compatibility key | `stateless`: rolls to replicas of the new key; `unbounded`: the update stops, install anew |
| `breaking` | the config hash | refuses the update, install anew |

A new installation interrupts the output and loses the commands.
[Known limits](limits.md#which-updates-keep-the-output) says what each update
costs, a singleton's too.

## Rules

A declared class may overstate a change but must not understate it. The build
checks two rules:

```mermaid
flowchart LR
  p["parameter"] --> s{"sizes a rate, block,<br/>geometry or cardinality?"}
  s -- yes --> br["must be breaking"]
  s -- no --> sw{"changes the plan<br/>in the sweep?"}
  sw -- yes --> ky["must be key or breaking"]
  sw -- no --> any["any class"]
```

- A parameter that sizes a domain's rate or block, an output geometry or
  an input family's cardinality is `breaking`. Every replica allocates
  by it, so no running set can move it. The rule reads the declaration,
  so it holds for every value.
- A parameter that changes what [`Component::plan`](../reference/declarations.md#function) computes is `key` or `breaking`.
  Replicas of one compatibility key run as peers and a roll keeps the
  key, so a `roll` change would leave peers with different input
  capabilities.

Nothing checks that a `roll` value stays out of the content. `reduce` can read
every parameter, so the author sees to it: a gain or a text that the output
shows is `key`. Declared `roll`, old and new engines run as peers with different
content during an update, and only the
[comparison of outputs](verification.md) can find it.

A new state field needs a default. A field removed, renamed or given another
type has no class either: a stored state that holds the field no longer
decodes, so the first new engine that reads one exits 78 and the update stops.
`mfdk check` finds it only where a [golden row](goldens.md) holds the field
away from its default, as MFDK-GLD-001. Raising the state version, as that
check advises, passes it, and the update still stops. A field at its default is
not stored, so the same update passes on a set without commands. Do not change
the default of an existing field: stored states leave the old default out, and
the new build reads its own.

A rate or block written as a literal has no declared class either. For a
domain with an output it is `breaking`: a release that changes it has
another config hash, and an update to it stops at its first replica.

Ports have no declared class: adding, removing, renaming or reordering an
input or output, or a member of a family, is `breaking`. The log and the
replicas' reports name a port by its index, so the port names in order
enter the config hash.

## The sweep

`Component::plan` computes the capabilities of each input declared
`caps_from_plan` from an instance's values and the member names of each
family in its values, `InputFlows`, or refuses an instance whose values
and members cannot run together. It defaults to no capabilities and no
refusal.
`Component::accept` judges one committed flow of one input, not an
instance, so the sweep does not call it.

```mermaid
flowchart LR
  values["instance values"] --> plan["plan"]
  members["family members"] --> plan
  plan -- "Ok" --> caps["caps of the caps_from_plan inputs"]
  plan -- "Err" --> refused["instance refused"]
  flow["committed input flow"] --> accept["accept"]
  accept -- "Ok" --> taken["input takes the flow"]
  accept -- "Err" --> absent["input Absent"]
```

The descriptor plans the default instance, then each instance that differs
from it in one parameter:

| Type | Values sampled |
|---|---|
| integer | both ends of its range, or of its type without one |
| `bool` | `true` and `false` |
| enum | every value |
| `Rational` | every value of its allowed-rate set |
| anything else | its default only |

An instance `plan` refuses is passed over, but the default instance must
plan. The descriptor is refused when `plan` answers one instance twice
differently, gives any planned instance caps for an input that does not
declare `caps_from_plan` or none for one that does, or changes its plan
under a `roll` parameter.

The sweep varies one parameter at a time, so a plan that changes only
under two parameters moved together is not seen. It has no instance
values, so a family has no members in it.
