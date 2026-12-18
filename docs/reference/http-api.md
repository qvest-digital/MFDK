# Command HTTP API

The `mfdk-api` crate answers a replica's command API over HTTP/1.1 and
HTTP/2. It checks each request before it reaches the log and hands it
to a backend, the replica that received it, which takes it to the log
and answers with the command's record.

## Routes

| Method and path | Answer |
| --- | --- |
| `POST /api/v1/commands/{name}` | the command's record: 202 scheduled, 200 applied or unchanged |
| `GET /api/v1/commands/{id}` | the record of command `id` |
| `POST /api/v1/commands/{id}:cancel` | the cancelled command's record |
| `GET /api/v1/commands?status=&key=` | the records with that status, of commands setting that key |
| `GET /api/v1/state?min_cursor=` | the state once the replica applied the log up to the cursor |
| `GET /api/v1/time` | the clock, the fence point, the stamping floor and the lead |
| `GET /api/v1/replicas` | the set, its leader and each replica's slack |
| `GET /api/v1/describe` | the API version, the descriptor digest, and each command's entry with its argument schema |
| `GET /api/v1/openapi.json` | the OpenAPI 3.1 document |

A command id is 32 lowercase hex digits.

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

Only `args` is required. An instant is written as IS-05 writes one,
`<seconds>:<nanoseconds>` since the TAI epoch.

| `activation.mode` | `requested_time` | Apply point |
| --- | --- | --- |
| absent, or `activate_immediate` | none | the earliest the set can make |
| `activate_scheduled_absolute` | an instant | that instant |
| `activate_scheduled_relative` | a duration | that long after the receiving replica got it |

`late` is `earliest` (the default) or `reject`; [Commands in the
log](../concepts/commands.md) says what each does, and what `expires`
and `preempt` do.

The headers a command request reads:

| Header | Meaning |
| --- | --- |
| `Idempotency-Key` | a resend under the same key, with the same payload, answers with the first command's record; at most 256 bytes |
| `Prefer: respond-async` | answer once the command is admitted, without waiting for the reducer |

```text
request -> body at most 64 KiB        413 too_large
        -> JSON, Idempotency-Key      400 malformed
        -> a declared command          404 not_found
        -> its operation's schema     422 schema
        -> 64 unanswered on the connection?  429 too_many_in_flight
        -> the backend                the record, or a problem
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

A retryable problem carries `Retry-After`.

| Code | Status | Retryable | Fields |
| --- | --- | --- | --- |
| `malformed` | 400 | no | |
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
| `locked` | 423 | no | `pending`, `activation_time` |
| `schedule_full` | 429 | yes | |
| `too_many_in_flight` | 429 | yes | |
| `not_applied` | 503 | yes | |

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
| `x-mfdk-role` | the role it needs |
