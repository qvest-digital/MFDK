# Change classes

Every parameter declares what a booking needs to take a new value of it,
with `#[mfdk(change = ..)]`. The class decides which digest the value
enters, and the digest decides which replicas may run side by side.

```mermaid
flowchart TD
  v["a parameter value changes"] --> c{"change class"}
  c -- roll --> r["rolling restart<br/>compatibility key and config hash kept:<br/>old and new replicas run as peers"]
  c -- key --> k["roll to a new compatibility key:<br/>replicas of the old and the new key<br/>do not run as peers"]
  c -- breaking --> b["fresh booking:<br/>a new config hash,<br/>no snapshot crosses it"]
```

| Class | Enters | A running set |
|---|---|---|
| `roll` | neither digest | restarts replica by replica; old and new values run as peers |
| `key` | the compatibility key | rolls to replicas of the new key |
| `breaking` | the config hash | is replaced by a new booking |

## Rules

A declared class may overstate a change but not understate it. The build
holds it there with two rules.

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
- A parameter that changes what `plan` computes is `key` or `breaking`.
  Replicas of one compatibility key run as peers and a roll keeps the
  key, so a `roll` change would leave peers with different input
  capabilities.

## The sweep

`Component::plan` computes the capabilities of each input declared
`caps_from_plan` from a booking's values and the member names of each
family of its claim, `InputFlows`, or refuses a booking whose values
and members cannot run together. It defaults to no capabilities and no
refusal.
`Component::accept` judges one committed flow of one input, not a
booking, so the sweep does not call it.

```mermaid
flowchart LR
  booking["booking values"] --> plan["plan"]
  members["family members"] --> plan
  plan -- "Ok" --> caps["caps of the caps_from_plan inputs"]
  plan -- "Err" --> refused["booking refused"]
  flow["committed input flow"] --> accept["accept"]
  accept -- "Ok" --> taken["input takes the flow"]
  accept -- "Err" --> absent["input Absent"]
```

The descriptor plans the default booking, then each booking that differs
from it in one parameter:

| Type | Values sampled |
|---|---|
| integer | both ends of its range, or of its type without one |
| `bool` | `true` and `false` |
| enum | every value |
| `Rational` | every value of its allowed-rate set |
| anything else | its default only |

A booking `plan` refuses is passed over, but the default booking must
plan. The descriptor is refused when `plan` answers one booking twice
differently, gives any planned booking caps for an input that does not
declare `caps_from_plan` or none for one that does, or changes its plan
under a `roll` parameter.

The sweep varies one parameter at a time, so a plan that changes only
under two parameters moved together is not seen. It has no claim, so a
family has no members in it.
