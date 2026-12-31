# Descriptor

A function's descriptor is canonical JSON. This page describes the parts
the crate `mfdk-describe` defines: canonical JSON, the type vocabulary
of commands, state and parameters, the canonical encoding of their
values, the descriptor document `describe` produces, and the lock beside
it.

## Canonical JSON

Canonical JSON is RFC 8785, the JSON Canonicalization Scheme:

- no whitespace;
- object members sorted by the UTF-16 code units of their names, so a
  name starting with U+10000 sorts before one starting with U+E000;
- strings escaped as ECMAScript's `JSON.stringify` escapes them: `\"`,
  `\\`, `\b`, `\t`, `\n`, `\f`, `\r`, other controls as `\u00xx`, every
  other character as it is;
- numbers written as ECMAScript writes an IEEE 754 double: `4.50` as
  `4.5`, `1E30` as `1e+30`, `-0` as `0`.

An integer that no double holds exactly, such as `2^53 + 1`, has no
RFC 8785 form. It is refused, never rounded.
Reading JSON text, an integer token beyond 64 bits is refused too, since
serde_json would otherwise read it as a rounded double.

A double between `2^53` and `1e21` in magnitude is written as an integer
token. Read back, a token that fits a `u64` or an `i64` is that integer,
refused unless a double holds it exactly, so the writer's own output in
this band is not always accepted back: the `u64` `2^63` is written
`9223372036854776000`. Every integer of the vocabulary's JSON form lies
within `2^53` in magnitude and never meets this.

## Type vocabulary

Commands, state and parameters are built from these types and no others.
Each type has a vocabulary form, which the descriptor carries, and a JSON
Schema. The schemas use only keywords JSON Schema draft-07 and 2020-12
share, and every struct schema is closed (`additionalProperties: false`).
A schema accepts what the codec accepts, with one exception: JSON
Schema's `integer` admits a number with a zero fractional part, such as
`1.0` or `1e2`, which the codec refuses as not an integer. No keyword
both drafts share excludes it.

| type | vocabulary form | value |
|---|---|---|
| `u8` `u16` `u32` `i8` `i16` `i32` | `{"u16": {"range": [1, 64]}}`, the range absent when it is the type's own | an integer |
| `u64` `i64` | `{"u64": {}}` | an integer of magnitude at most `2^53 - 1` |
| `bool` | `{"bool": {}}` | `true` or `false` |
| `rational` | `{"rational": {}}` | `{"numerator": n, "denominator": d}`, `d >= 1`, not reduced: `2/4` is not `1/2` |
| `idx` | `{"idx": {}}` | a media index, `0` to `2^53 - 1` |
| `string` | `{"string": {"maxLen": 64}}` | at most `maxLen` Unicode code points |
| `flowId` `sourceId` | `{"flowId": {}}` | a lowercase hyphenated UUID of version 1 to 5 and the RFC 4122 variant, IS-04's resource id pattern |
| `enum` | `{"enum": {"values": ["tff", "bff"]}}` | one of the values |
| `list` | `{"list": {"u8": {}, "maxLen": 8}}`, the item type's form with `maxLen` | at most `maxLen` items, in order |
| `set` | `{"set": {"string": {"maxLen": 8}}}`, the item type's form | distinct integers, strings, ids or enum values |
| `map` | `{"map": {"key": {"flowId": {}}, "value": {"bool": {}}}}` | an object; the key type is a string, id or enum |
| `option` | `{"option": {"u8": {}}}`, the item type's form | `null` or a value of the item type, which is not an option |
| `struct` | `{"struct": {"<field>": <entry>}}` | an object of the fields |

64-bit integers stop at `2^53 - 1` so that every integer has one exact
canonical form and reaches an ECMAScript client unchanged.

A struct field's entry is its type's object with members beside the
type name: `default`, the value an absent field takes, written with every
field of it present; `change` on parameters, one of `roll`, `key` and
`breaking`; `provisional` on a `breaking` parameter's undecided default;
`view` on state fields; and `description`. A field without a default is
required. A `Rational` parameter with an allowed-rate set carries it in
its type object, `{"rational": {"rates": [..]}}`. A rendering can leave
the descriptions out, so documentation edits change nothing that is
compared.

```json
{"struct": {
  "ch": {"u16": {}},
  "gain": {"i32": {"range": [-9600, 2400]}, "default": 0, "change": "key"}
}}
```

Every field of a state type, at any depth, carries a default. Every
parameter carries a default and a change class. The parameter names
`redundancy`, `timing` and `metrics` are the MFDK's, for the
[mode keys](#profile-and-mode-keys), the [timing keys](#timing-keys)
and the metrics keys: `metrics.inputLatenessHistogram`, offered to a
component with inputs, class `roll`, default `false`, turns on each
input's commit lateness histogram
([observability](observability.md)).

## Canonical encoding

State, command arguments and parameter values are encoded one way. The
encoding is the canonical JSON of the value with every struct field
equal to its default left out and set items in ascending order: integers
by value, strings by UTF-16 code units. A state written before a
defaulted field existed therefore decodes, and encodes to the same bytes
as a state that holds the field's default.

```mermaid
flowchart LR
  V["value<br/>(any member and item order,<br/>defaults present or absent)"]
  F["full value<br/>(every field present,<br/>sets in order)"]
  C["canonical value<br/>(fields equal to their<br/>default left out)"]
  B["bytes<br/>(RFC 8785)"]
  V -- "check against the type,<br/>fill defaults" --> F
  F -- "drop defaults" --> C
  C -- "canonical JSON" --> B
  B -- "decode: parse, check, fill" --> F
```

Encoding takes a value with defaulted fields present or absent and any
member or item order. Decoding takes only canonical bytes and returns
the full value. It refuses a value of another type, a member the struct
does not declare, a missing field without a default, and bytes that are
not the canonical encoding of what they hold.

A function declares a bound on the length of its state's canonical
encoding, by default 1 MiB (1048576 bytes). The codec does not check
it.

## Document

`#[mfdk::function]` names a type, and that type implements `Component`:
its parameter, command and state types, and `describe`, which declares
the rest on a `Describe` builder. The descriptor renders both, with
every default resolved and the descriptions included, as RFC 8785
bytes. The lock holds the descriptor's SHA-256.

```mermaid
flowchart LR
  types["Config, Command, State<br/>(derives)"] --> desc
  describe["Component::describe<br/>(Describe builder)"] --> desc
  desc["descriptor<br/>(RFC 8785 bytes)"] -- "sha256" --> lock["lock"]
  ext["extension versions,<br/>Cargo.lock checksums"] -- "pins" --> lock
  desc --> dfile["mfdk.descriptor.json"]
  lock --> lfile["mfdk.lock.json"]
```

```rust
impl Component for TcGen {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = Params;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7);
        d.nmos(Nmos::on());
        d.domain(TICK)
            .rate(Rate::param(Config::GRAIN_RATE))
            .execution(Exec::SoftRtPull)
            .compute_us(1_000)
            .ahead_ms(40);
        d.output(TC)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3)
            .nmos_sender()
            .anc(&[(0x60, 0x60)]);
    }

    // reduce and derive: examples/timecode/src/lib.rs
}
```

`anc` only announces the packet types: the author writes the packets into
the grain, and MFDK neither frames nor checks them. The timecode example
does not frame them yet: its grain holds the label and the user bits, two
little-endian `u32`, not `video/smpte291` packets.

The top level holds `format` (`mfdk-descriptor/v1`), `function` (name and
compute version), `parameters` (the author's fields), `types` (the named
struct types the state and parameters use), `components` (one), and the
function-level keys: `nmos`, `platforms`, `secrets`,
`metrics`, `logEvents`, `telemetry` and `extensions`, and when declared
`cpuBaseline`, `ui`, `clock` and `seriesBudget`. A struct
type that derives `State` is written once in `types` and referenced as
`{"ref": "<name>"}`; one name for two different types is refused.
Command arguments are written inline.

`schemas/mfdk-descriptor-v1.schema.json` and
`schemas/mfdk-lock-v1.schema.json` are the JSON Schemas (2020-12) of the
two files.

### Length of a data grain

`max_bytes` is the length of every grain of the output, not only a bound:
`process` gets that many bytes, zeroed, and all of them are committed as the
grain's `grainSize`, 4096 where the output declares none. A shorter payload is
followed by zeros, and no call commits fewer bytes for one tick. A reader that
takes the payload's length from `grainSize` therefore needs an output that
declares the exact length:

```rust
d.output(ANC)
    .domain(TICK)
    .format("video/smpte291")
    .max_bytes(38)
    .identity(Identity::L3);
```

Where the length changes from tick to tick, declare the longest one and let
the content say where it ends, as the packet count and the data counts of
ancillary packets do. An event output declares the room for its
[envelope](../concepts/mxl-io.md#event-envelope).

### Defaults

| Key | Default |
|---|---|
| profile | singleton |
| replicas | 3 within 3 to 7, written only where lockstep is offered |
| state class, maxBytes | `stateless`, 1048576 |
| state signalMaxBytes | none: an `unbounded` component declares it |
| domain block, depth | 1, 1 |
| domain execution | `soft-rt-pull` for a tick of 10 ms or more, else `hard-rt` |
| domain ahead | none: the domain writes no earlier than the clock |
| rt | `capabilities` with a `hard-rt` domain, else `none`; `require: none`, `strict: false` |
| input and output `group`, `role` | omitted, see [port groups](../concepts/nmos.md#port-groups-and-receiver-capabilities) |
| input caps, offset, margin | the input's formats, 0, `auto` |
| family cardinality | 1 to 1 |
| L3 video output verify | `sampled` |
| data or event output maxBytes | 4096, [all of them committed](#length-of-a-data-grain) |
| nmos | IS-04, IS-05 and IS-12 off; no `workers`, see [IS-12](../concepts/nmos.md#is-12-device-model) |
| platforms | linux/amd64, linux/arm64 |
| telemetry maxHz | 25 |

A rate given as a parameter is taken at its default for the execution
default. A block given as a parameter is taken at its default for the
execution default, and its range gives the block sizes the function
accepts.

A telemetry topic's `type` is a scalar, `bool`, `u8` to `u64`, `i8` to
`i64`, `f32` or `f64`, a fixed array of one, such as `f32[2]`, or a
struct of these, such as `{"struct": {"peak": "f32[2]", "clips": "u32"}}`;
`maxHz` is 1 to 60. A client receives a `u64` or `i64` as a decimal
string. [Telemetry topics](../concepts/telemetry.md) says how a function
declares and publishes one.

### Checks

A refusal gives the JSON Pointer of the entry. Check the matching
section first.

#### Mode and state under `/components/0`

- `witness()` without lockstep, `per_booking` with `Mode::Singleton`,
  `per_booking(Mode::TwoPlusWitness).witness()`, a default mode not
  offered, or `persistent` without the singleton;
- replicas outside 3, 5 and 7, a default outside its range, or replicas
  without lockstep;
- a state type without `#[mfdk(version = N)]`, or whose `{}` decodes to
  something other than its `Default`;

#### Domains and sizes under `/components/0/domains` and ports

- no clock domain or more than one, a domain without rate or
  `computeUs`, a depth outside 1 or 2, a rate parameter that is not a
  `Rational`, a state bound of zero bytes, or an
  `ahead.maxMs` of 0;
- a block, a geometry dimension, a channel count or a cardinality
  maximum of zero, or one naming no integer parameter with a declared
  range whose values are all at least 1, since the admission checks and
  the chart take a count at its largest value, or a cardinality whose
  minimum exceeds its maximum;

#### Ports under `/components/0/inputs` and `/components/0/outputs`

- an input without formats, caps of another kind or without formats, a
  frame on caps not a video input's or channels on caps not an audio
  input's, a cardinality on a single port, or a fill the
  [port's kind](../concepts/mxl-io.md#input-state-and-source) does not
  take, on an input or an output;
- an output without a domain or format, naming an undeclared domain, an
  audio or video output without a geometry, a geometry, `verify`,
  `maxBytes`, `anc` or capacity on a kind that has none, `verify` on an
  output not at L3, interlace or colorimetry on a geometry not a video
  literal, a geometry following no declared video input, `maxBytes`
  above 4096, or an event output without a capacity or with one of
  zero;

#### Names and limits across the document, including `/metrics` and `/logEvents`

- a port name declared twice among the inputs or among the outputs, or
  a secret, metric, log event, telemetry topic, extension, device
  resource, platform or CPU baseline platform declared twice;
- an empty string where the descriptor writes a name, no
  platform, a secret without keys, or a device count of zero;
- a command declared twice, without keys or an apply mode, with a name, a
  key or a `max_ahead_ms` outside the
  [command rules](declarations.md#commands); the Rust derive refuses
  these when it compiles;
- a metric or log event name other than lower-case letters, digits and
  underscores, not starting with a digit;
- metrics that export more series than the series budget, 500 unless
  `series_budget` declares it: a counter or gauge exports one, a
  histogram 19;
- a function name the runtime's own series or log events take: `mfdk`,
  `mxl` or `otlp`, alone or before a hyphen, or a subsystem of the
  runtime's events such as `replica` or `exit`;
- a log event field named twice, or named `ts`, `level`, `event`,
  `msg`, `kind`, `function`, `namespace`, `pod` or `index`, the keys
  every record carries;
- an NMOS sender or receiver while IS-04 is off, a log event of more
  than five fields, or a telemetry array of no items or rate outside 1
  to 60;

#### Cross-field checks on `/components/0/state`, outputs and platforms

- an `unbounded` component on a `soft-rt-pull` domain, which has no
  tick boundary to snapshot its signal state at;
- an `unbounded` component whose type does not derive
  `mfdk::Snapshot`, by which a donor copies its signal state, refused at
  start with exit 78 as well;
- an `unbounded` component offering lockstep or 2 + W on a domain above
  depth 1 (`depth`), refused at start with exit 78 as well: its donor
  copies once a tick has settled and before the next one computes, and
  above depth 1 a tick settles at the earliest at the next one's due;
- an `unbounded` component without `signal_state_max_bytes`, a
  `stateless` one with it, or a value of zero; on a profile offering
  lockstep or 2 + W, a value above 256 MiB, the largest core a donor
  sends, or one whose copy fails the copy check below;
- an audio output of a profile offering lockstep or 2 + W that is not
  at L3, a followed video input without a static frame cap, an event
  output whose envelope, `8 + capacity x (2 + maxEventBytes)` bytes,
  exceeds its `maxBytes`,
  a platform narrowing to both platforms or without a reason, or a CPU
  baseline without a reason;

#### Uses of `/parameters` and admission

- a rate parameter without an allowed-rate set (`rates`): the
  admission checks and the output rings are taken at every rate an
  instance can choose;
- a name pattern that does not compile, does not anchor every branch at
  `^` and `$`, or holds a nested class or a class set operation (`&&`,
  `--`, `~~`), which RE2 does not have and reads as literal characters;
- an accelerator `arch` naming no string parameter of class `key`;
- a parameter that sizes a domain's rate or block, an output geometry
  or an input family's cardinality and is not `breaking`;
- a domain the admission checks refuse, or an instance the change-class
  sweep refuses: see [Change classes](../concepts/change-classes.md).

### Admission

Admission refuses a configuration if the declared compute time,
output timing or state copy cannot fit the domain's schedule.
A [donor](../concepts/joins.md#the-donors-copy) copies state for a
joining replica. A tick settles when its output is committed or
withheld. The [fence](../concepts/contact.md#the-fence) guards that
decision.

For example, take a stateless video domain at 25/1, block 1 and
depth 2. At 40 ms per tick, the 6 ms fence leaves 34 ms. A
`computeUs` of 34001 fails. With 34000 the compute and fence fit.

`Admission::check` takes one domain at one rate and one block, in
integers. The descriptor runs it at the literal rate or at each value
of the rate parameter's allowed-rate set, each at the smallest and the
largest accepted block. Each bound is linear in the block or the
minimum of linear terms, so those two blocks hold the extremes; the
donor's copy below is checked at two more. `computeUs` is the p99.99
compute per tick at the largest accepted block; a smaller block takes
it scaled linearly. The checks use these durations:

- [Tick timing](../concepts/scheduler.md#a-ticks-instants): tau is the
  tick period, C the scaled compute time, J the wake jitter, K the
  delay to earliest commit and D the hold after that.
- [Contact](../concepts/contact.md#the-fence): w is the 6 ms contact
  window, also where a set of a shorter tick starts below it.
- The domain table below gives the latency bound b and fence time f.

| Check | Holds when | Refused at |
|---|---|---|
| depth 1 in place | a domain with a video, data or event output has a tick of at least 2w | `depth` |
| latency | C + J <= the latency bound below, J taken as 0 | `computeUs` |
| throughput | C + f <= tau: the compute and the fence fit the tick | `computeUs` |
| half tick | an `unbounded` component offering lockstep or 2 + W computes within half a tick | `computeUs` |
| donor at depth 1 | an `unbounded` component offering lockstep or 2 + W is at depth 1; with a video, data or event output its tick is then at least 2w, and a shorter one takes a singleton or no signal state, either at depth 2 | `depth` |
| donor's copy | an `unbounded` component offering lockstep or 2 + W copies `signalMaxBytes` at 2 GB/s within the slack s below | `state/signalMaxBytes` |

These checks hold for a singleton too, which decides no tick with
peers. A component that offers lockstep or 2 + W at depth 1 also leaves
2.25 ms of the hold K + D free, for video and data at most
`min(10 ms, tau - w) - 2.25 ms` of compute and for audio 7.75 ms.
[`mfdk check`](check.md) and a redundant
[start](../concepts/runtime.md#start-checks) refuse it as
`compute_exceeds_hold`; building the descriptor does not.

The copy check is `Admission::check_copy`. A donor's tick thread copies
its signal state once tick k0 has settled, committed or withheld, and
before tick k0 + 1 computes, so the copy delays no commit of k0. Tick
k0 + 1 computes from the end of the copy and is on time when it is done
by its bound, a tick after k0's; b is the latency bound below.

- Video and data, and a domain without outputs, which the lane gates
  as video, `s = tau - C - w`. Tick k0 + 1 waits for k0 to settle, at
  the latest at k0's withhold instant, w after k0's bound.
- Audio, `s = min(tau, max(b, tau - w)) - C`. Tick k0 + 1 computes
  when due even if k0 has yet to settle.

  | Tick duration | Audio slack |
  |---|---|
  | `tau <= b` | `tau - C` |
  | `b < tau <= b + w` | `b - C` |
  | `tau > b + w` | `tau - C - w` |

The catch-up term `(1 + budget) tau - C` always exceeds `tau - C`.
At fixed C the middle interval is flat. At depth one, b is fixed
and C scales with block size, so slack can fall as blocks grow.
For audio at that depth, `Admission::copy_blocks` also checks the
last block at or below b + w and the next block if in range. At 50/1 with
half a tick of compute the slack is 4 ms, a copy of 8 MB; at 25/1 with
1 ms of compute 33 ms, 66 MB; at 48 kHz with 1 ms blocks and half a
tick of compute 0.5 ms, 1 MB. 2 GB/s is the rate of a `memcpy`; a list
of a type deriving `Snapshot` copies slower, which the check does not
see ([Declarations](declarations.md#field-types)).

A domain with a video, data or event output is discrete; any other is
audio, a domain without outputs too, though its donor's copy takes the
discrete slack above.

| Domain | latency bound at depth 1 | latency bound at depth k > 1 | f |
|---|---|---|---|
| discrete | K + D: the smaller of 10 ms and tau - w | tau - w | 0 at depth 1, w above it |
| audio | K + D: 10 ms | K + D: (k - 1) tau + 10 ms | 0 |

Above depth 1 a discrete domain's commit of tick k blocks until the
tick is committed or withheld, at the latest at the withhold instant
[due(k)](../concepts/contact.md#the-fence) + K + D + w. Tick k + 1 is
fenced by `due(k + 1) + K + D`, so it computes within tau - w at every
depth above 1: at 25/1 a discrete domain is allowed 34 ms of compute at
depth 2. The time f from the end of the
compute to the fence is taken at its bound w. An audio commit returns
once the block is in the ring, so audio keeps K + D and f = 0. J, the
wake jitter, and the staging copy are measured where the function
runs, so the build takes them as 0. Where the latency bound lies above
the tick, the throughput bound is the one that refuses: 48 kHz audio
at block 256 and depth 2 is allowed 15.33 ms of latency and 5.33 ms of
compute. A joiner
replays the log at twice real time, hence the half tick. The
throughput and half-tick checks multiply both sides by the rate's
numerator and the largest block, so nothing rounds; a product beyond
128 bits is refused at `rate`.

A refusal of a field of the state points at the field's entry under
`/components/0/state/type/struct`, and one of a command argument under
the command's `args`; a field of a nested struct is named by its path
of field names below that entry.

### Profile and mode keys

The profile lists the modes an instance may run in: `singleton`, `lockstep`
and, with `witness`, two engines and a witness (`2w`). Without
`.default(..)` the default is the singleton where offered, else
lockstep.

The descriptor's `parameters` holds the function's own fields. The mode
keys are the MFDK's, derived from `profile` by `Profile::redundancy`
into the group `redundancy` of the closed parameter set, with a key only
where it tells offered modes apart. Each key is `breaking` and defaults
from the default mode.

| Profile | Modes | Keys |
|---|---|---|
| `singleton()` | singleton | none |
| `lockstep()` | lockstep | none |
| `lockstep().witness()` | lockstep, 2w | `witness` |
| `per_booking(Mode::Lockstep)` | singleton, lockstep | `enabled` |
| `per_booking(Mode::TwoPlusWitness)` | singleton, 2w | `enabled` |
| `per_booking(Mode::Lockstep).witness()` | singleton, lockstep, 2w | `enabled`, `witness` |

`enabled: true` runs the redundant mode of `per_booking(m)`: lockstep
for `Mode::Lockstep`, two engines and a witness for
`Mode::TwoPlusWitness`. `enabled: false` runs a singleton, and `witness`
is then ignored.

`.persistent()`, on a profile that offers the singleton, keeps a
singleton's journal on a persistent volume, so its commands survive the
pod. It is part of the function, and no chart value turns it on.

### Timing keys

The group `timing` holds the MFDK's timing keys of an instance, derived
from the component as the mode keys are from the profile. A domain
declares `ahead: {maxMs}` with `.ahead_ms(ms)`, in C
`mfdk_d_domain_ahead_ms`; at least 1.

| Key | Offered | Change | Default |
|---|---|---|---|
| `raiseMs` | a component with an output | `breaking` | 1: the raise allowance in ms an output's member flows publish beside its starting write lateness; 0 allows no raise |
| `aheadMs` | a domain declaring `ahead` | `breaking` | 0: how far ahead of the clock the domain writes, at most `ahead.maxMs`; a singleton only ([writing ahead](../concepts/scheduler.md#writing-ahead)) |
| `inputs.<entry>.offset` | every input | `breaking` | the declared `offset.initial`, in input grains, at least 0 |
| `inputs.<entry>.floorMs` | every input | `roll` | the declared `margin.floorMs`, else none: the floor for a flow without a [lateness tag](../concepts/verification.md#margin-floor) or an absent one |

`<entry>` is an input's name, or a family's name for every member of the
family; no key names one member. `aheadMs` above the declared
`ahead.maxMs` is refused. A component has one clock domain, so it has
at most one `ahead.maxMs`. The config hash takes the `breaking` keys,
each only where it differs from its baseline: `raiseMs` 1, `aheadMs` 0,
each offset 0. The declared `ahead.maxMs` only bounds `aheadMs`, so a
domain that newly declares `ahead`, configured at 0, keeps its hash.
Changing only `floorMs` rolls the instance and preserves its config
hash. A breaking timing change requires a fresh instance, which
[loses the commands](../concepts/limits.md#which-updates-keep-the-output). The runtime
reads each input's offset and floor from these keys.

### Digests and keys

```mermaid
flowchart LR
  cmd["command entry<br/>(defaults resolved, docs out)"] -- "sha256 of RFC 8785" --> digest["digest"]
  desc["descriptor"] --> comps["key components"]
  comps --> key["compatibility key"]
  kv["instance: key values"] --> key
  core["core and binary:<br/>content and NMOS projection versions,<br/>admission bounds, target triple,<br/>CPU baseline, version and digest<br/>of content-affecting extensions"] --> key
  bv["instance: breaking values,<br/>mode keys, family members"] --> hash["config hash"]
  ports["descriptor: ports in order"] --> hash
  domain["descriptor: rate, block and depth<br/>of a domain with an output"] --> hash
```

A domain's depth is a key component. The rate, block and depth of a
domain with an output, as declared, also enter the config hash, so a
release that changes one of them needs a fresh install rather than a
roll. A replica computes the tick at which an update passes the output
from one compatibility key to the other from its own rate and block, and
two that differ in them could both commit a tick. The depth moves the
write lateness and earliest commit the outputs publish, which readers
size their margins by. A domain without an output publishes nothing and
keeps its depth in the compatibility key alone. An update to such a
release halts at exit 78 on the first restarted pod.

Each command entry carries `digest`: the SHA-256 of the RFC 8785 bytes
of the entry with every default resolved and descriptions and `ui` left
out. An omitted and an explicit default hash alike, and a doc edit keeps
the digest.

`key::key_components` reads the compute version, the state derivation
version and `maxBytes`, an `unbounded` component's `signalMaxBytes`,
each domain's depth, the names of the
content-affecting extensions and the device backends from a descriptor.
`key::compatibility_key` adds the instance's `key` values and the facts
of the core and the binary, which the caller passes as `key::Core`; its
CPU baseline is the one the binary is built at, the descriptor's raised
`cpuBaseline` for that arch where one is declared, and of the
extensions it links the key takes the pins, version and artifact
digest, of the content-affecting ones only. An extension is
content-affecting unless `describe` registers it with
`Extension::not_content_affecting`, so replicas that differ only in
another extension peer. A content-affecting extension of the descriptor
that `Core::extensions` does not pin is refused with
`key::UnpinnedExtension`, naming it.

`key::config_hash` covers the instance's `breaking` values, the mode its
mode keys select, the names of the input and output ports in the order
the descriptor declares them, and the member names of each input and
output family. Replicated entries name a port by its index, so adding,
removing, renaming or reordering a port is a breaking change; a refusal
over the hash lists the instance's ports in order.
The mode is resolved against the profile, an omitted key taking the
default mode's value, so `{"enabled": false}` and
`{"enabled": false, "witness": true}` hash alike. All three digests are
SHA-256 over RFC 8785 bytes.

`family::resolve` maps an instance's port names to the descriptor's ports:
a literal name first, then the first family of the direction, in
declaration order, whose pattern matches. Members are ordered byte-wise.
An unmatched port and an input family outside its cardinality are
refused; a cardinality bounded by a parameter the instance omits takes
the parameter's default. Patterns are matched with the `regex` crate,
byte-wise with Unicode classes off. Its syntax is close to RE2's; the
two constructs it adds inside a class, nesting and set operations, are
refused at describe, and ASCII port names match alike under both.

`descriptor::provisional` lists the JSON Pointer of every entry marked
provisional: a profile, a geometry or a `breaking` parameter default.

### Lock and the descriptor test

`mfdk.lock.json` holds `format` (`mfdk-lock/v1`), `descriptor` (the
digest of the descriptor's bytes), `commands` (each command's digest),
`key` (the key components) and, when an extension declares a version,
`extensions`: each such extension's pin, its `version` and the
`digest` `Cargo.lock` records, a registry package's checksum
(`sha256:<hex>`) or a git package's commit (`git:<commit>`), `null` for
a path package or a C extension. It holds no host-dependent field, and
bytes that are no JSON have no lock. `check_lock` compares a lock with
the lock of the descriptor beside it and the pins it holds, and returns
those pins. At start the runtime also refuses a lock that does not pin
an extension at the version the binary links, or pins one it links no
version of. The digest is what `Cargo.lock` held when the lock was
written; start does not check it.

```text
Extension::package(name, version)  -> pin: version, Cargo.lock checksum
                                       or git commit
Extension::version(v), mfdk_ext_v1  -> pin: version, digest null
no version                          -> no pin: a content-affecting
                                       extension is refused, exit 78
```

`#[mfdk::function]` emits the test `mfdk_descriptor_is_current`. It runs
`describe` twice and refuses a declaration that differs between the two
calls, then compares the descriptor and the lock with the files in the
crate's directory, byte for byte. A stale descriptor fails with
`<path> is stale; MFDK_BLESS=1 cargo test rewrites the descriptor and
the lock:` and one line per differing entry: `+` only in the new
descriptor, `-` only in the old, `~` in both. A stale lock beside a
current descriptor fails with the same message for the lock, and no
entry lines. `MFDK_BLESS=1 cargo test` writes both files.

A run that passes also prints the domain's derived press-to-commit: how
long after the leader accepts an immediate command the first tick
carrying it commits. It is a finding and fails nothing. cargo shows it
with `--show-output`:

```sh
cargo test -p mfdk-example-gain --locked mfdk_descriptor_is_current -- --show-output
```

```text
press-to-commit of domain audio at 48000/1, block 48, singleton: 38.3 ms after a first-arrival upstream (margin 33.2 ms), 58.3 ms after an ordered one (margin 53.2 ms)
press-to-commit of domain audio at 48000/1, block 48, replicated: 56.3 ms after a first-arrival upstream (margin 33.2 ms), 76.3 ms after an ordered one (margin 53.2 ms)
press-to-commit of domain audio at 48000/1, block 960, singleton: 59.2 ms after a first-arrival upstream (margin 33.2 ms), 79.2 ms after an ordered one (margin 53.2 ms)
press-to-commit of domain audio at 48000/1, block 960, replicated: 77.2 ms after a first-arrival upstream (margin 33.2 ms), 97.2 ms after an ordered one (margin 53.2 ms)
```

There is a line for every rate, for the smallest and the largest block,
and for each kind of mode the profile offers, `replicated` covering
lockstep and 2 + W. A domain without outputs has none. The figure is
`L + tau + K + C`, with the terms of the
[admission checks](#admission). L is the least lead a command is
stamped with, `c + w + 2g + M`: c is 4 ms, g the declared clock guard,
6 ms by default, and M the input margin. Aligning to the tick grid adds
up to one tick, and a command with a build lead adds that lead.

A singleton has no w and no g, and
[reduces a tick](../concepts/reducer.md#when-a-tick-is-reduced) at least
20 ms before it is due. Its figure is `c + max(tau + M - X, 20 ms) + K + C`,
X being its [write-ahead](../concepts/scheduler.md#writing-ahead), which the
printed line takes as 0. Its leader accepts a command only once it is
[on disk](../concepts/reducer.md#a-singletons-journal).

The descriptor does not say what an input will read, so M is the
[margin floor](../concepts/verification.md#margin-floor) for one assumed
upstream: a replicated generator on another node, with the domain's own
rate, block and depth, a margin of 2 ms and the default raise allowance.
M is that floor less the input's content offset at the domain's rate,
and 0 without inputs. A deeper chain or a raised margin makes M, and so
the figure, larger.

With inputs a line has two figures, which differ by the 20 ms tolerance
of an ordered merge in the floor. The ordered one applies wherever the
runtime counts that tolerance, which
[Margin floor](../concepts/verification.md#margin-floor) describes; the
first-arrival one applies where it does not. A replicated audio output,
and any output below L3, is merged in order, an L3 video, data or event
output by first arrival.
