# Descriptor

A function's descriptor is canonical JSON. This page describes the parts
the crate `mfdk-describe` defines: canonical JSON, the type vocabulary
of commands, state and parameters, and the canonical encoding of their
values.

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

A struct field's entry is its type's object with up to three members
beside the type name: `default`, the value an absent field takes, written
with every field of it present; `change` on parameters, one of `roll`,
`key` and `breaking`; and `description`. A field without a default is
required. A rendering can leave the descriptions out, so documentation
edits change nothing that is compared.

```json
{"struct": {
  "ch": {"u16": {}},
  "gain": {"i32": {"range": [-9600, 2400]}, "default": 0, "change": "key"}
}}
```

Every field of a state type, at any depth, carries a default. Every
parameter carries a default and a change class. The parameter name
`redundancy` is the MFDK's: for a function that offers more than one
redundancy mode, the MFDK adds the group `redundancy: {enabled, witness}`
to the closed parameter set, both `breaking`.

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
