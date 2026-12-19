# Command HTTP API

The `mfdk-api` crate answers a replica's command API over HTTP/1.1 and
HTTP/2. It checks each request before it reaches the log and hands it
to a backend, the replica that received it, which takes it to the log
and answers with the command's record.

A replica serves it at `MFDK_API_LISTEN` when that is set. Its backend
takes a command to the leader and follows it to its answer, as
[Commands in the log](../concepts/commands.md) describes. Every
replica keeps the records, each once it applied the entry that
admitted the command, so any one answers for any command it applied;
a command reads 404 on a replica that has not applied that entry yet,
and a keyless one admitted before a replica started from a snapshot
reads 404 there. A client that reads 404 from another replica right
after a 202 retries the read, or reads from the replica that answered
the 202. The
runtime builds no
authenticator yet, so a replica refuses every request 401.

## Routes

| Method and path | Answer |
| --- | --- |
| `POST /api/v1/commands/{name}` | the command's record: 202 scheduled, 200 applied or unchanged |
| `GET /api/v1/commands/{id}` | the record of command `id` |
| `POST /api/v1/commands/{id}:cancel` | the cancelled command's record |
| `GET /api/v1/commands?status=&key=` | the records with that status, of commands setting that key |
| `GET /api/v1/state?min_cursor=` | the replica's view and its cursor, once the view reached `min_cursor` |
| `GET /api/v1/time` | the clock, the fence point, the stamping floor and the lead |
| `GET /api/v1/replicas` | the set, its leader and each replica's slack |
| `GET /api/v1/describe` | the API version, the descriptor digest, and each command's entry with its argument schema |
| `GET /api/v1/openapi.json` | the OpenAPI 3.1 document |

A command id is 32 lowercase hex digits.

## The view

`GET /api/v1/state` answers with the view the replica's reducer last
recorded and the cursor that names it:

```json
{
  "cursor": "...",
  "view": {
    "state": {"gain": []},
    "config": {"block": 48, "channels": 16, "max_ramp_ms": 5000},
    "io": {
      "inputs": {"audio-in-01": {"liveness": "live", "fill": "silence"}},
      "outputs": {"audio-out": {"enabled": true}}
    }
  }
}
```

| Member | Holds |
| --- | --- |
| `state` | the component's state with every field, defaulted ones too, but those declared `view = skip`; null before the first tick |
| `config` | the booking's values of its key- and breaking-class parameters |
| `io.inputs` | per input port, `live` or `lost` by the set's liveness observations, and the fill it declares or null |
| `io.outputs` | per output port, `enabled`; no control disables an output |

Every replica that reduced the same ticks holds the same view.

A cursor is an opaque string with three properties:

- A later view of the same history has a cursor that reaches it, so
  `min_cursor` set to a cursor a replica answered with is reached on every
  replica once it holds that view or a later one.
- Two equal cursors name equal views.
- A cursor of another history, after the set's log started fresh, names
  nothing in this one and is reached at once.

A replica whose view has not reached `min_cursor` within 2 s answers
`not_applied`. A `min_cursor` that is no cursor is `malformed`.

## A command request

```json
{
  "args": {"tc_frames": 90000},
  "activation": {"mode": "activate_scheduled_absolute", "requested_time": "1766102400:0"},
  "late": "reject",
  "expires": "1766102401:0",
  "preempt": false
}
```

Only `args` is required, and `activation` for a command that does not
declare the immediate mode. The schema offers only the modes the command
declares in `timing.modes`. An instant is written as IS-05 writes one,
`<seconds>:<nanoseconds>` since the TAI epoch.

| `activation.mode` | `requested_time` | Apply point |
| --- | --- | --- |
| absent, or `activate_immediate` | none | the earliest the set can make |
| `activate_scheduled_absolute` | an instant | that instant |
| `activate_scheduled_relative` | a duration | that long after the receiving replica got it |

`late` is `earliest` or `reject`, by default what the command declares,
and only `reject` for a command declared `late: reject`; [Commands in the
log](../concepts/commands.md) says what each does, and what `expires`
and `preempt` do.

The headers a command request reads:

| Header | Meaning |
| --- | --- |
| `Idempotency-Key` | a resend under the same key, with the same payload, answers with the first command's record; at most 256 bytes |
| `Prefer: respond-async` | answer once the command is admitted, without waiting for the reducer |

Without `Prefer: respond-async`, an immediate command is answered once
it is final. One still not final 2 s after its apply point, moved by
each restamp, is answered 202 with its record as it stands, `scheduled`.

```text
request -> Idempotency-Key                400 malformed
        -> 64 unanswered on the connection?  429 too_many_in_flight
        -> body at most 64 KiB, JSON      413 too_large, 400 malformed
        -> an established identity        401 unauthenticated
        -> a declared command             404 not_found
        -> the command's role             403 forbidden
        -> its operation's schema         422 schema
        -> preempt with the preempt role  403 forbidden
        -> the backend                    the record, or a problem
```

The body is checked against the request schema of the command's
operation in the OpenAPI document the API serves, and its arguments
are encoded in the canonical encoding.

## Problems

An error is an RFC 9457 problem, `application/problem+json`:

```json
{
  "type": "urn:mfdk:problem:locked",
  "title": "A scheduled command locks a key the command sets",
  "status": 423,
  "code": "locked",
  "retryable": false,
  "pending": "0123456789abcdef0123456789abcdef",
  "activation_time": "1766102400:0"
}
```

A retryable problem carries `Retry-After`: `0` for `not_serving`, `1`
for the others.

| Code | Status | Retryable | Fields |
| --- | --- | --- | --- |
| `malformed` | 400 | no | |
| `unauthenticated` | 401 | no | |
| `forbidden` | 403 | no | |
| `not_found` | 404 | no | |
| `method_not_allowed` | 405 | no | `Allow` header |
| `too_late` | 409 | no | |
| `command_unavailable` | 409 | yes | |
| `too_large` | 413 | no | |
| `schema` | 422 | no | `errors`: `pointer` and `message` each |
| `too_soon` | 422 | no | `earliest` |
| `too_far_ahead` | 422 | no | |
| `expired` | 422 | no | `record`, when the command was admitted |
| `idempotency_mismatch` | 422 | no | |
| `idempotency_expired` | 422 | no | |
| `refused_at_apply` | 422 | no | `record` |
| `check` | 422 | no | |
| `locked` | 423 | no | `pending`, `activation_time` |
| `schedule_full` | 429 | yes | |
| `too_many_in_flight` | 429 | yes | |
| `internal` | 500 | no | the code the server failed to find |
| `not_applied` | 503 | yes | |
| `not_serving` | 503 | yes | |
| `not_commitable` | 503 | yes | |
| `issuer_unreachable` | 503 | yes | sign-in only |

## OpenAPI

The document has one operation per command, `POST
/api/v1/commands/{name}` with `operationId` the command's name. Its
request body schema holds the command's closed argument schema, its
responses list the problem codes each status answers with, and its
extensions carry the declaration from the descriptor:

| Extension | Value |
| --- | --- |
| `x-mfdk-digest` | the command digest |
| `x-mfdk-keys` | the keys it sets |
| `x-mfdk-effect` | `set` or `step` |
| `x-mfdk-timing` | its apply modes, late policy and `maxAheadMs` |
| `x-mfdk-lock` | `none` or `scheduled` |
| `x-mfdk-quantise` | how its apply point is quantised |
| `x-mfdk-role` | the role it needs |

## Identity and roles

The API takes requests only from an identity that the function given
to `Api::new` establishes from the request's headers; without one,
every request is refused 401. A read needs `viewer`. A command needs
the role it declares, or a role above it, in the order `viewer`,
`operator`, `admin`; a cancel needs `operator`, and a request with
`preempt: true` needs the role `preempt` as well.

A cancel takes an `Idempotency-Key` as a command does.

## Records

| Field | Meaning |
| --- | --- |
| `id`, `name`, `status` | the command, and where it stands |
| `activation` | the requested activation and `activation_time`, the apply point |
| `late_by`, `restamps` | how late it was stamped, how often it was restamped |
| `reason` | why it failed or was voided |
| `idem` | the idempotency key it was sent under |
| `revision` | the log index of the entry that admitted it |
| `cancellable_until` | its apply point less the lead it was stamped with: an estimate |

A command voided or cancelled before it applied is answered 200 with
its record, whose `status` says so.
