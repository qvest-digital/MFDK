# Declarations

A function declares its parameters, commands and state as Rust types. The
derives `Parameters`, `Commands` and `State` turn each type into a
[vocabulary type](descriptor.md#type-vocabulary), and the attribute
`#[mfdk::function]` names the function. A function depends on the `mfdk`
crate, which re-exports the derives, the traits and the value types.

```mermaid
flowchart LR
    rust["Rust type + #[mfdk(..)]"] --> derive["derive"]
    derive --> ty["vocabulary Type"]
    derive --> value["AsValue: Rust value <-> JSON"]
    ty --> descriptor["descriptor entry, JSON Schema"]
    ty --> codec["canonical codec"]
    value --> codec
```

A command crosses the log as its name and its canonical arguments:

```mermaid
flowchart LR
    cmd["Cmd value"] -->|"name(), args()"| json["JSON"]
    json -->|encode| bytes["canonical bytes"]
    bytes -->|decode| full["JSON, every default written"]
    full -->|"from_args(name, ..)"| back["Cmd value"]
```

## Field types

| Rust type | Vocabulary type | Needs |
|---|---|---|
| `u8` to `u64`, `i8` to `i64` | the integer of that width | `range` optional |
| `bool` | `bool` | |
| `String` | `string` | `max_len` |
| `Vec<T>` | `list` | `max_len` |
| `BTreeSet<T>` | `set` of integers, `Idx`, strings, enums or ids | `max_len` for strings |
| `BTreeMap<K, V>` | `map`, keys strings, enums or ids | `max_len` for string keys |
| `Option<T>` | `option` | what `T` needs |
| `Idx` | `idx` | |
| `Rational` | `rational` | |
| `FlowId`, `SourceId` | `flowId`, `sourceId` | |
| a type deriving `State` | `struct` or `enum` | |

A 64-bit integer holds values up to 2^53 - 1 in magnitude, as the
vocabulary does; a larger value does not encode. An index since the epoch,
about 9e10 at 50/1 and 9e13 at 48000/1, times a step in fractions of a
pixel or a sample can exceed that, which a test that starts at index 0
does not show. Floats, `HashMap`,
`HashSet`, `usize` and tuples are refused at compile time. The declared
type cannot have generic parameters. Its fields can use the containers
in the table, such as `Vec<T>` and `Option<T>`.

The value of a [telemetry topic](../concepts/telemetry.md) derives
`Telemetry` instead and takes other field types.

A signal state, the `self` of `process`, derives `Snapshot` instead.
It has no vocabulary type: `Snapshot` copies the raw bytes of each
field in declaration order, one `memcpy` per run of integers, floats or
`bool`s, and allocates nothing, so a class-3 donor's tick thread runs
it ([Joins](../concepts/joins.md#the-donors-copy)). A field is an
integer of any width, `f32`, `f64`, `bool`, an array, a `Vec` or a
`Box<[T]>` of one, or a type deriving `Snapshot`; `#[mfdk(skip)]`
leaves a field out, and the joiner takes it from `Default`. Any other
field type does not compile. A type deriving `Snapshot` implements
`Default`, which a joiner builds the state with and a list of the type
grows by.

```text
gain: f32   line: Vec<f32>                                   taps: Box<[f32]>
4 bytes     len u64, capacity u64, 4 x len bytes (memcpy)    len u64, 4 x len bytes
```

- A list carries its length and its capacity, a boxed slice its
  length. The tick thread allocates nothing, but `mem::swap`,
  `mem::take` or `Vec::swap` move an allocation between fields, so a
  list may hold the capacity `Default` gave another, and a boxed slice
  another's length. The joiner gives each list the donor's capacity and
  each boxed slice the donor's length, off RT, and holds the donor's
  state and the headroom of each of its lists.
- The lists and boxed slices of one state hold at most 256 MiB of items
  in all, a zero-sized item counted as one byte; a core (the encoded signal state) naming more is
  refused.
- [Admission](descriptor.md#admission) takes the copy at 2 GB/s, the rate of a `memcpy`. A list of
  a type deriving `Snapshot` copies field by field for each item, slower
  than that, and admission does not see it.

## Attributes

| Derive | On | Keys |
|---|---|---|
| `Parameters` | field | `default` and `change = roll \| key \| breaking` (both required), `range`, `max_len`, `rates`, `provisional` |
| `Commands` | variant | `name`, `keys`, `effect = set \| step`, `timing(modes, max_ahead_ms, late)`, `lock = none \| scheduled`, `role = viewer \| operator \| admin`, `ui(label, unit, group, order, continuous, max_rate_hz)` |
| `Commands` | argument | `default`, `range`, `max_len` |
| `State` | type | `version` |
| `State` | field | `default`, `range`, `max_len`, `view = skip` |
| `Snapshot` | field | `skip` |

- `range = lo..=hi` takes integer literals inside the field type's values.
- `default` takes a value of the field's type, or a literal the type reads:
  `"50/1"` for a `Rational`, an id's text for a `FlowId`, an integer for an
  `Idx`, a string literal for a `String`.
- A state field without `default` takes its type's `Default`. The derive
  implements `Default` for a state struct from these defaults, so decoding
  `{}` gives `Default::default()`; a second `Default` for the struct does
  not compile.
- A state field with `range` but no `default` compiles only when its type
  is written as an integer, whose default 0 the `range` must hold, or as
  an `Option`, whose default is `None`. Any other type, such as an alias,
  needs a `default`.
- The derive names a field's type by the last segment of its path, after
  taking off parentheses and the invisible group around a `macro_rules!`
  `$t:ty` or `$d:expr`. When the function is compiled it refuses
  - an integer literal default outside the field's `range`, or without a
    `range` outside the integer type or `Idx` the type names;
  - a `range` outside the integer type the type names, through an
    `Option`;
  - an integer literal default or a `range` beyond 2^53 - 1 in magnitude,
    whatever the type;
  - a string literal default longer than `max_len` for a `String`, text a
    `Rational` cannot read for a `Rational`, and text that is not an IS-04
    resource id for a `FlowId` or a `SourceId`.
- Anything else is checked when the type is validated, which encode and
  decode do first, answering `InvalidType` for a default outside its
  declaration: a default written as another expression, and text for a
  type named otherwise, such as an alias of `Rational`. A state's
  `Default::default()` panics on text its type cannot read.
- `rates = ["25/1", "50/1"]` restricts a `Rational` parameter to an
  allowed-rate set, written as `{"rational": {"rates": [..]}}` in the
  descriptor and as an `enum` in its JSON Schema; the codec refuses a
  value outside it. The derive refuses it on another type, empty, with
  a value repeated or not of the form `"n/d"`, or with a literal
  default outside the set.
- `change` is the parameter's [change class](../concepts/change-classes.md):
  what a new value costs a running instance.
- `provisional` marks the default of a `breaking` parameter as one a
  template or a tool chose, not yet decided; the derive refuses it on
  any other class.
- `view = skip` leaves a state field out of the view a client reads.
- `version` is the derivation version of a component's state type,
  `State::VERSION`; a state type nested in another needs none. It is part of
  the compatibility key, and a field removed, renamed or retyped
  [can stop an update](../concepts/change-classes.md#rules) whatever it says.
- A doc comment on a field or variant is its description.
- Each parameter field gets a const naming it, `GRAIN_RATE` for
  `grain_rate`.
- Top-level parameters cannot use the [reserved names](descriptor.md#type-vocabulary).

## Commands

A variant is one command; its named fields are the arguments. The command
name is `name`, or the variant's name in snake case: `TimeOfDay` is
`time_of_day`. Names are lower-case letters, digits and underscores, and
unique within the enum.

| Key | Default | Declares |
|---|---|---|
| `keys` | `["/<name>"]` | JSON Pointers into the state the command writes, without placeholders |
| `effect` | `set` | `set`: the command sets the values under its keys, and a later `set` on an overlapping key voids a late command instead of a restamp reverting it; `step`: it changes them by a step and voids nothing, but a later overlapping `set` voids it too |
| `timing.modes` | `immediate`, `absolute`, `relative` | the apply modes the command takes |
| `timing.max_ahead_ms` | 300000 | how far ahead of now an apply point may lie, 1 to 86400000 (24 h) |
| `timing.late` | `earliest` | what a request for an instant already past gets: the earliest safe instant, or with `reject` a refusal |
| `lock` | `none` | with `scheduled`, a scheduled command locks what it sets until it applies |
| `role` | `operator` | the role the command is declared for |
| `ui` | none | presentation hints, written only into a descriptor with documentation |

The descriptor entry lists keys, outputs and modes sorted, so the order of
the attribute does not change it. Any other change of an entry but its
description and `ui`, and a command removed, is one a running set
[refuses](../concepts/limits.md#which-updates-keep-the-output).

The derive refuses an enum without variants. A function that takes no
commands sets `type Command = mfdk::NoCommands;`, which declares none.

## Function

```rust
#[mfdk::function(name = "tcgen", compute_version = 1)]
pub struct TcGen;
```

`name` is a DNS label (RFC 1123) of at most 63 characters. Both values are
the `Function` trait's constants `NAME` and `COMPUTE_VERSION`.
The type implements `Component`, whose `describe` declares the rest and
whose `reduce` and `derive` apply commands: see
[Commands in the log](../concepts/commands.md#applying). The attribute
emits the test that checks the committed descriptor and lock, see
[Document](descriptor.md#document), and the entry points `mfdk_reduce`
and `mfdk_derive`: not generic and never inlined, so every binary that
runs the function calls the same compiled code.

Tick k of a domain with block B covers the indices `kB` to `(k+1)B - 1` of
the domain's rate, counted from the TAI epoch, not from the start of the
process: `t.index()` is the first. A command's apply point is always a tick's
start: an instant inside a block moves to the next one. The command is in the
state from that tick on, and in `reduce`, `ctx.index(D)` is its first index.

### State class

`stateless`, the default, is right exactly when `process` needs nothing from
an earlier tick: each output follows from `t.index()`, the inputs read in this
tick, the parameters and the replicated state. That covers more than it seems:

- a tone's phase or a running count, computed from `t.index()`;
- a ramp or a fade, computed from the index `reduce` stored when the command
  applied, as [gain](../../examples/gain/) does.

A filter's memory, a delay line, a hold or an average over earlier input is
content from earlier ticks: declare `StateClass::Unbounded` and
`signal_state_max_bytes`. A running set of such a function cannot take a
raised compute version
[by an update](../concepts/limits.md#which-updates-keep-the-output), so do not
declare it without need. [Join classes](../concepts/joins.md#join-classes) says
what the set does with either.

An input declared with `InputDecl::caps_from_plan()` gets its
capabilities from `Component::plan` instead of a fixed list. Both forms
use a nonempty subset of the input formats. A frame is a maximum. An
audio channel count is exact: a flow with more or fewer channels is
refused and the input reads its fill. Without a frame or channel count
the input takes any. See
[receiver capabilities](../concepts/nmos.md#port-groups-and-receiver-capabilities).
[Change classes](../concepts/change-classes.md#the-sweep) explains
how the build checks the plan.
