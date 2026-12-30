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
and a keyless one that ended before the state a replica loaded from a
snapshot reads 404 there, unless that replica saw it end. A client that reads 404 from another replica right
after a 202 retries the read, or reads from the replica that answered
the 202. `MFDK_AUTH_MODE` says who may use it ([Identity and
roles](#identity-and-roles)).

A replica serves at most 256 connections at once and closes another
unanswered. View streams take at most 192 of them, so 64 stay for
commands, sign-in and reads; another stream is closed with
[1013](#the-view-stream) and can be tried again. Either limit, once
reached, is logged as `command_api.full`.

It closes a connection that served no request for 30 s, which a view
stream is not subject to. An answer counts as served once it is ready,
so one a client takes longer than that to read can be cut off. A
request body not received within 30 s is `malformed`.

## Routes

| Method and path | Answer |
| --- | --- |
| `POST /api/v1/commands/{name}` | the command's record: 202 scheduled, 200 applied or unchanged |
| `GET /api/v1/commands/{id}` | the record of command `id`; `not_found` for an id that is none |
| `POST /api/v1/commands/{id}:cancel` | the cancelled command's record |
| `GET /api/v1/commands?status=&key=` | the [records](#records) with that status, of commands that set the key, a JSON Pointer such as `/mode`, one below it or one above it; one that no command sets answers `[]`. A record holds no arguments; those of a pending command are in the stream's [`pending`](#the-view-stream) topic |
| `GET /api/v1/state?min_cursor=` | the replica's view and its cursor, once the view reached `min_cursor` |
| `GET /api/v1/ws` | the view stream, a WebSocket ([The view stream](#the-view-stream)) |
| `GET /api/v1/time` | `tai`, the replica's clock, and `floor`, the highest [stamping floor](../concepts/commands.md#stamping) its log recorded: it moves only with a log entry, so on a set without commands it can lie far behind `tai`. Both are instants |
| `GET /api/v1/replicas` | the set and its leader as the answering replica knows them: its own node id `replica`, the `leader` or null, the `term`, the `voters` and `learners`, and the log index `applied`; before the first it is null, on a singleton 0 |
| `GET /api/v1/describe` | the API version, the descriptor digest, and each command's entry with its argument schema, and the `telemetry` topics with their type and `maxHz` |
| `GET /api/v1/openapi.json` | the [OpenAPI 3.1 document](#openapi) |
| `GET /api/v1/asyncapi.json` | the [AsyncAPI 3.0 document](#asyncapi) of the view stream |
| `GET /` and every path not below `/api` or `/auth` | the function's [own UI](#a-functions-own-ui), where it declares one; `not_found` otherwise |

A command id is 32 lowercase hex digits. A node id is a 64-bit number,
written in decimal as a string: most are above 2^53, where a JSON number
loses digits in a browser. A query value with a percent escape that is
not two hex digits, or that is not UTF-8 once decoded, is `malformed`,
and so is a `status` other than those the [OpenAPI document](#openapi)
lists.

## The view

`GET /api/v1/state` answers with the view the replica's reducer last
recorded, the cursor that names it, and as `asOf` the tick boundary it
was recorded at, an instant as a command's activation time is written.
The reducer can run ahead of the clock, so `asOf` can lie some
milliseconds past the `tai` of `/time`
([when a tick is reduced](../concepts/reducer.md#when-a-tick-is-reduced)):

```json
{
  "cursor": "...",
  "asOf": "1734567890:500000000",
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
| `state` | the component's state with every field, defaulted ones too, but those declared `view = skip`; null until a command first changes the state, while the function runs on its defaults |
| `config` | the instance's values of its key- and breaking-class parameters |
| `io.inputs` | per input port, `live` or `lost` by the set's liveness observations, and the fill it declares or null |
| `io.outputs` | per output port, `enabled`: false while an [IS-05 activation](../concepts/nmos.md#connection-api) has the sender disabled or without a flow |

Every replica that reduced the same ticks holds the same view. The view
at a tick boundary holds what applies from the tick that starts there:
each command whose apply point is that boundary or earlier, and each
input's liveness and each sender's activation from its change at or
before it.

The cursor moves when a command changes the state, a fault Void
applies, an input's liveness changes or a sender is activated, to that
apply point or that change, on every replica alike; a later boundary with none of them
keeps it, and a snapshot of the log carries it, so a replica that
joins names the view as the others do.
A command that changes only fields declared `view = skip` moves it too,
with the view and its hash as they were. A replica that restores an
older state, from before a fault's tick or from a snapshot, names it at
the boundary its cursor named last, so a cursor never moves back.

A cursor is an opaque string with three properties:

- A later view of the same history has a cursor that reaches it, so
  `min_cursor` set to a cursor a replica answered with is reached on every
  replica once it holds that view or a later one.
- Two equal cursors name equal views.
- A cursor of another history, after the set's log started fresh, names
  nothing in this one and is reached at once.

A replica whose view has not reached `min_cursor` within 2 s answers
`not_applied`. A `min_cursor` that is no cursor is `malformed`.

## Rust client

Use the [mfdk-client crate](../../crates/mfdk-client/src/lib.rs) from a
checkout. Add it as a path dependency alongside Tokio (features
`macros` and `rt`) and `serde_json` version 1. Set `CONTROL_API` to the
function URL ending in `/api/v1`. This reader uses a fixed bearer from
`ACCESS_TOKEN` and prints the stream as JSON.

```rust
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), mfdk_client::Error> {
    let token = std::env::var("ACCESS_TOKEN")?;
    let mut client = mfdk_client::Client::new(
        &std::env::var("CONTROL_API")?, move || Some(token.clone())
    )?;
    println!("{}", client.get("describe").await?);
    loop {
        println!("{}", client.next_event().await?);
    }
}
```

Keep one client per function and user. For expiring credentials, supply
a closure that reads the latest token for that user. Each HTTP read and
stream upgrade asks again. A 401 retries the read once. A 4003 close
reconnects. Another refusal before sync returns an error. Call `renew()`
to reconnect after rotating the token; [Revoke a key](chart.md#revoke-a-key)
has the steps. Use HTTPS for bearer tokens.

Keep polling. A lost connection or 750 ms without a pong after sync
starts a reconnect with jitter. Only a snapshot or resume resets the
backoff and authentication retry. Closes 4004, 1008 and 1009 return
errors with the close code. Bound the wait with a Tokio timeout.

For a second engine, start `standby()` after welcome and keep polling
the primary while the search runs. It tries up to 16 upgrades, with a
growing pause after each that fails or is refused, then gives none. Poll
both clients, maintain a view for each and check `replica()` after
reconnects. Issue commands on the primary alone. Call
`primary.promote_if_needed(&mut standby)` after status changes and
on a timer. It switches after 250 ms of lost contact, unavailable
commands, halt or departure while the distinct standby stays healthy.
On true, swap the two views. The cursors have switched with the
connections. Unsent work follows the primary.

Replace the view on snapshot, keep it on resume and apply each delta
in order. The client delivers the messages below unchanged and tracks
the cursor. A command record's cursor never advances the view.

Queue a timecode command once after the first snapshot. Each call
generates a fresh 128-bit random id and returns it for correlation.

```rust
let id = client.issue(serde_json::json!({
    "type": "command", "name": "jam", "args": {"tc_frames": 1}
}))?;
```

Up to 64 unanswered messages fit. Poll for an `ack` or `problem` with
that id. Broadcast records omit the caller, so even a matching `idem`
cannot settle a call. A lost reply, promotion after send, `not_applied`
or three seconds without an answer yields an `unknown` event with the
id. The command may still apply. The client never resends an attempted
write because the server can evict its key at any time. Check the
effect before deciding whether to issue a new action.

## Browser module

Serve [mfdk.js](../../clients/browser/mfdk.js),
[worker.js](../../clients/browser/worker.js) and
[protocol.js](../../clients/browser/protocol.js) together as JavaScript
on the same HTTPS origin as the API. Copy all three from the same
revision when upgrading. The module uses a dedicated worker and the
browser's [session cookie](#browser-sign-in). No build step is needed.

This page sends one command to the timecode example. The button stays
busy until the call settles. The page shows the current view separately.
As a function's [own UI](#a-functions-own-ui), whose default policy
refuses inline scripts, it needs the script in a file of its own:
`<script type="module" src="./app.js"></script>`.

```html
<button disabled>Jam</button>
<output></output>
<pre></pre>
<script type="module">
import { connect } from "./mfdk.js";
const client = connect({ base: "/api/v1", standby: true });
const button = document.querySelector("button");
const output = document.querySelector("output");
let available = false;
function update() {
    button.disabled = !available || button.hasAttribute("aria-busy");
}
client.addEventListener("status", ({ detail }) => {
    available = detail.contact === "ok" && detail.commands === "available" && !detail.leaving;
    update();
});
client.addEventListener("view", ({ detail }) => {
    document.querySelector("pre").textContent = JSON.stringify(detail.view);
});
client.addEventListener("error", ({ detail }) => {
    available = false;
    output.textContent = String(detail);
    update();
});
button.onclick = async () => {
    button.setAttribute("aria-busy", "true");
    update();
    try {
        const record = await client.command("jam", { tc_frames: 1 });
        output.textContent = record.status;
    } catch (problem) {
        output.textContent = problem.code ?? String(problem);
    } finally {
        button.removeAttribute("aria-busy");
        update();
    }
};
</script>
```

- `command(name, args, options)` takes the optional envelope fields
  such as `activation`. Each call generates a fresh id. It resolves with
  the acknowledged record or rejects with the problem. A lost reply,
  `not_applied` or three seconds without an answer gives status
  `unknown`. Check the effect before issuing another command. The worker
  never replays an attempted write.
- `set(name, args, key)` is for commands with effect `set`. Give each
  independent control a stable string key. The newest unsent value per
  name and key replaces the previous one, which resolves with status
  `superseded`. The limit is `ui.maxRateHz` from `describe`, else 50 Hz.
- `view` carries the view and cursor, plus `applyAt` for deltas. The
  worker estimates the boundary from the welcome TAI clock and elapsed
  time since receipt. Network delay and browser scheduling affect
  display time. `pending` carries the current list. `command`, `commands`
  and `status` carry the corresponding stream messages. The module asks
  for no telemetry topic.
- `sync` names a snapshot or resume. After sync and every three
  seconds the worker reads `describe`. A changed descriptor digest
  raises `schemaChanged` even if the view stayed compatible. Changed
  command UI hints raise `uiChanged`. These events describe HTTP
  responses. During a roll another build may answer HTTP, so hints
  such as rate limits can differ from the stream's until the builds
  converge. The API exposes no page bundle digest.
- Optional `standby` searches for a second engine for as long as the
  page lives. While each try reaches the engine in use, the pause
  between tries grows to at most 30 s. A healthy standby
  takes over after disconnect or at least 250 ms of uninterrupted
  loss of contact or command availability while the standby is healthy.
  A direct switch needs matching visible cursors and no queued deltas.
  Otherwise the worker reconnects from the last displayed cursor.
- The worker detaches a silent socket after 750 ms without a pong and
  gives a new connection six seconds to sync. It checks the session on initial sync, at
  renewal, on close 4003 or after three abnormal closes without sync.
  A second 4003 without a sync between ends the retries with an `error`
  event of that code: the user is signed in without the `viewer` role.
  A 401 or redirect takes the page to sign-in. Call `client.close()`
  to stop the worker and settle outstanding calls as unknown.

## A function's own UI

`describe` declares the files of a web UI, which the function serves on
the API's origin:

```rust,ignore
d.ui(Ui::embedded(mfdk::include_ui!("web/dist")), None);
d.ui(Ui::dir("/srv/ui"), Some(
    "default-src 'self'; img-src 'self' data:; frame-ancestors 'self'; base-uri 'self'",
));
```

`include_ui!` puts the files of a directory of the crate into the
binary. The UI's own build fills that directory first: without it, or
without an `index.html` in it, the function does not compile. `Ui::dir`
reads a directory of the image once, as the function starts, and keeps
its files in the engine's memory: a changed file is served after a
restart. The function refuses to start without its `index.html`, or
where the files hold more than 32 MiB together. The pod's user, 65532 by
default, must be able to read them: run `chmod -R a+rX` on the directory
before the image build. The self-check does not read them. C declares a
directory with [`mfdk_d_ui`](c-abi.md). The [tally](../../examples/tally/) example
serves a page.

- A path that names no file answers `index.html`, so a page's own
  routes load it. One that ends like an asset, `.js` or `.png`, is
  `not_found` instead. Nothing outside the directory is served,
  through a path or a symlink. Names with a leading dot, such as `.env`,
  are left out, but `.well-known`.
- The files need no sign-in: the page loads first, and its requests to
  the API say whether to send the user to
  [`/auth/login`](#browser-sign-in). Put nothing secret in them.
- A file with a content hash in its name is cached for good: 8 letters
  and digits with an upper-case letter and a digit, or 16 hex digits or
  more, after the name's last `-` or `.`, as in `index-B4xRk2Qz.js`. Any
  other is revalidated by its `ETag`.
- The second argument is the Content-Security-Policy, by default
  `default-src 'self'; frame-ancestors 'self'; base-uri 'self'`. It
  allows the view stream, the [browser module](#browser-module) and its
  worker, and the way to sign-in. It refuses inline scripts and styles,
  and a page of another origin that frames this one to have its buttons
  pressed. A declared policy replaces the default whole, so repeat
  `frame-ancestors` in it.
- A page's connections, up to six over HTTP/1.1, count among the 256 a
  replica serves. A download that takes more than 35 s on a connection
  with no other request is cut.
- While a rolling update replaces the replicas, a page and its assets can
  come from two builds, and an asset only the other build has is
  `not_found`; loading the page again after the update mends it.

## The view stream

`GET /api/v1/ws` upgrades to a WebSocket of JSON text messages, each an
object whose `type` names it:

```text
client                               replica
  hello {v: 1, resume?, topics?}  ->
                                  <-  welcome {v, replica, tai}
                                  <-  status {replica, contact, leader,      topic status
                                              halted, commands, leaving}
                                  <-  snapshot {cursor, asOf, view,          no cursor held
                                                commands, pending?}
                                      | resume {from, commands, pending?},   a cursor held
                                        delta ...
                                      | behind {}, close 4002                one not reached
                                  <-  delta {cursor, applyAt, ops, entries}  each change
                                  <-  commands {log, name, enabled}          an enable
                                  <-  pending {log, add | change | remove}   topic pending
                                  <-  command {cursor?, id, status, record}  topic pending
  command {id, name, args,        ->
           activation?, late?}
  cancel {id, target}             ->
                                  <-  ack {id, record, cursor?}              each answered
                                      | problem {id, problem}
  credit {topic, n}               ->
                                  <-  telemetry {topic, slot, t, value}  topic telemetry:<name>,
                                                                         one per credit
  ping {t}                        ->
                                  <-  pong {t}
                                  <-  ping {t}                           every 5 s
  pong {t}                        ->
```

- `topics` is a list of `view`, `status`, `pending` and
  `telemetry:<name>` for each telemetry topic the function declares;
  `view` and `status` when absent.
  `status` comes after `welcome` and again whenever it changes.
- `welcome` and `status` name the `replica` by its node id. In `status`,
  `contact` is `ok` while the replica hears a majority of the set and
  `lost` otherwise; `leader` says whether it leads and `halted` whether
  it is halted. `commands` is `available` while a leader is known, and
  `unavailable` with `reason` `no_leader` otherwise. A leader cut off
  from its majority still counts itself, so read `contact` too: while it
  is `lost`, commands are refused `not_applied`. `leaving` turns
  `true` once the replica departs; within 1 s it closes every stream
  1001.
- A `snapshot` is the answer of `GET /api/v1/state`. A `delta` carries
  the cursor of the view it makes, its boundary as `applyAt`, the RFC
  6902 `add`, `remove` and `replace` operations that turn the view
  before it into that view, and the ids of the commands that apply
  there.
- `resume` names a cursor of an earlier stream, on this replica or
  another. The replica answers `resume` and the deltas after it when it
  holds that cursor, and a snapshot otherwise: a cursor of another
  history, one older than the last 4096 changes or 8 MiB of operations
  the replica keeps, or one whose view it never held. A cursor of this
  history its view does not reach within 2 s is answered `behind` and
  closed 4002.
- A stream that falls behind the changes the replica keeps takes a
  snapshot; one whose client takes longer than 5 s to take a message is
  dropped.
- A change that leaves the view as it was sends no `delta`; the next
  one carries the cursor past it.
- `commands` in a `snapshot` or `resume` maps each command the
  replica's build declares to `{"enabled": bool}`: a command is enabled
  once an entry enabling its digest committed, and requests for it are
  refused `command_unavailable` before. An enable taken later is a
  `commands` event with the index of the log entry admission last
  took, within 1 s.
- On the `pending` topic a `snapshot` or `resume` carries `pending`,
  the client commands admitted and still to apply, each `{id, name,
  args, applyAt, key, record}`, `key` the JSON Pointers it sets. A
  command admitted later is a `pending` event with `add`, and one
  restamped a `pending` event with `change` `{id, applyAt, key}`. One
  that applies, leaves the state as it was or is refused as it applies
  leaves with a `command` event, `status` `applied`, `unchanged` or
  `refused`, after the `delta` of its change and at its cursor; one
  cancelled, expired or voided leaves with `remove` `{id, reason}`.
  Each `pending` event carries `log` as `commands` does.
- A stream without the `view` topic gets no `snapshot`, `resume`, `delta`
  or `commands`, and its `command` events and acks hold no `cursor`. On
  the `pending` topic it gets each command already pending as an `add`.
- Pending events are the replica's own reads of its admission, taken as
  it admits commands, as its view steps and every second. A command
  admitted and gone between two reads may never be sent, and `log` is
  the index admission had taken at the read: it never goes down on one
  stream, and another replica may name a later one for the same event.
  After a reconnect or a move to another replica, the `snapshot` or
  `resume` holds the pending commands as they are.
- A `command` holds a command request's body, as `POST
  /api/v1/commands/{name}` takes it, with the command's `name` and as
  `id` the client key it is sent under, as `Idempotency-Key` names it
  over REST. A `cancel` names the command it cancels by `target`. Each
  needs the same role as its REST request. The answer is an `ack`
  with the record or a `problem`. The `ack` of a command that applied comes
  after the `delta` of its change and carries the view's `cursor`; that
  of a scheduled one comes after its `pending` `add`. A stream that fell
  behind takes a `snapshot` in place of the deltas and gets no `ack` of a
  command whose change that already holds. A stream holds at most 64
  calls unanswered, and the next is answered `too_many_in_flight`.
- A [telemetry topic](../concepts/telemetry.md) named in `topics` is
  sent only against credit: `credit` names the `topic` as `topics` does
  and lets `n` more of its messages come, at least 1. A stream holds at
  most 8 per topic, and more is cut to 8. A `telemetry` message uses one
  up. It carries the `slot` in the set of the engine that computed it, 0
  for a singleton, the start of its tick as `t`, in TAI, and the `value`,
  with `null` for a float that is not finite and a decimal string for a
  `u64` or `i64`. When the stream sends a `snapshot` because it fell
  behind, the credit of every topic drops to zero, so grant it again
  after each `snapshot`.
- The replica pings every 5 s, and the client answers with the same
  `t`. The replica answers a client's ping at once, so a client that
  pings more often sees a lost link in its own time.

The complete client message can be up to 65 KiB. For a command, the
server removes `type`, `id` and `name`, then encodes the remaining JSON
again. A message between 64 and 65 KiB passes the size check on the
stream, but a re-encoded body over 64 KiB gets a `too_large` problem.
The extra space covers the stream fields.

| Close code | Why |
| --- | --- |
| 1001 | the replica departs. A singleton that stops ends the connection without a close code |
| 1009 | a client message longer than 65 KiB: a command body's 64 KiB and 1 KiB for the stream's members |
| 1013 | the replica serves its most streams, 192; try again after a pause |
| 4002 | the resume cursor was not reached, or a ping is still unanswered when the next is due |
| 4003 | the request lacks the `viewer` role, or the stream's credentials no longer carry it: expired, signed out or revoked; by session cookie, also an upgrade from another origin |
| 4004 | no `hello` within 5 s, a first message that is no `hello` of version 1, a topic not offered, or a message after it other than `ping`, `pong`, `command`, `cancel` or `credit`, or a `credit` for a topic the `hello` did not name or without a positive `n` |
| 4005 | the replica could not read its view, or departs |

A request to `/api/v1/ws` that is no WebSocket upgrade is `malformed`.
An upgrade without the `viewer` role completes and closes 4003 at once,
since a browser sees a refused handshake only as 1006. An upgrade by
session cookie needs the function's own origin, as a state change by
cookie does: its `Origin`, or with none `Sec-Fetch-Site: same-origin`,
since the stream carries commands and shows the state. A bearer token
needs neither. The replica
checks the upgrade's credentials again at each `command` and `cancel`
and every second, and closes 4003 once they no longer carry the
`viewer` role, so a stream keeps no access past its token or session.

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
| absent, or `activate_immediate` | none; one given is ignored | the earliest the set can make, after the immediate commands before it ([on a singleton](../concepts/reducer.md#a-singletons-journal)) |
| `activate_scheduled_absolute` | an instant | that instant |
| `activate_scheduled_relative` | a duration | that long after the receiving replica got it; the record names the instant, as `activate_scheduled_absolute` |

`late` is `earliest` or `reject`, by default what the command declares,
and only `reject` for a command declared `late: reject`; [Commands in
the log](../concepts/commands.md) says what each does, and what
`expires` and `preempt` do.

The headers a command request reads:

| Header | Meaning |
| --- | --- |
| `Idempotency-Key` | At most 256 bytes, scoped to issuer and subject. Reusing the key with the same payload returns the original record only while the server retains it. |
| `Prefer: respond-async` | answer once the command is admitted, without waiting for the reducer |

The query `?wait=observed` has the answer wait until the command is
[on air](#waiting-for-the-output); any other value of `wait` is
answered 400 `malformed`.

[Admission](../concepts/commands.md#admission) retains the record
of a command while it is pending and for 15 minutes of stamping floor
time after it. The shared 384 KiB limit can evict the oldest records of
ended commands sooner. A retry after expiry or eviction can run the
command again. The [Rust client](#rust-client) never resends an attempted write.

A command answered 200 or 202 has its record's path,
`/api/v1/commands/{id}`, in `Location`. Without `Prefer: respond-async`,
an immediate command is answered once it is final. One still not final
2 s after its apply point, moved by each restamp, is answered 202 with
its record as it stands, `scheduled`. One case takes an answer
`applied` back: a command that most engines fault on is
[voided](../concepts/faults.md#the-leaders-verdict). Its record then says
`voided`, and the state no longer holds it.

```text
request -> Idempotency-Key                400 malformed
        -> 64 unanswered on the connection?  429 too_many_in_flight
        -> readable body at most 64 KiB   413 too_large, 400 malformed
        -> an established identity        401 unauthenticated
        -> a declared command             404 not_found
        -> the command's role             403 forbidden
        -> valid JSON                     400 malformed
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

`detail` says what is wrong in this request, where there is more to say
than the title. A retryable problem carries `Retry-After: 1`.

| Code | Status | Retryable | Fields |
| --- | --- | --- | --- |
| `malformed` | 400 | no | |
| `unauthenticated` | 401 | no | |
| `forbidden` | 403 | no | |
| `not_found` | 404 | no | `id`, when the first copy of a resend has no record here |
| `method_not_allowed` | 405 | no | `Allow` header |
| `too_late` | 409 | no | `record` of the command to cancel, null for an id this replica does not know |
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
| `internal` | 500 | no | the code the server failed to find |
| `not_applied` | 503 | yes | |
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
| `x-mfdk-role` | the role it needs |

Its `State` schema is the answer of `GET /api/v1/state` for this
function: the state's fields without those declared `view = skip`, and
the key- and breaking-class parameters.

## AsyncAPI

The document describes `GET /api/v1/ws` as one channel with a `ws`
binding: the messages a client sends under `client.<type>`, and those the
replica sends under `replica.<type>`. `client.command` has one schema per
command, its request body with `type`, `id` and `name`, and
`replica.snapshot` holds the view as the `State` schema does. A function
without commands has no `client.command`, and one without telemetry
topics no `client.credit` and `replica.telemetry`; the latter has one
schema per topic. The close codes and the order
of the messages are [above](#the-view-stream).

## Identity and roles

Without an identity from the `Authenticator` given to `Api::new`, an
otherwise valid REST request gets 401. A [command request](#a-command-request)
can fail earlier, for example on body size. A valid [view stream](#the-view-stream)
upgrade succeeds without `viewer`, then the socket closes with 4003.

A read needs `viewer`. A command needs the role it declares, or a
role above it, in the order `viewer`, `operator`, `admin`; a cancel
needs `operator`, and a request with `preempt: true` needs the role
`preempt` as well.

A cancel takes an `Idempotency-Key` as a command does.

The runtime builds the authenticator from the environment:

| variable | |
|---|---|
| `MFDK_AUTH_MODE` | `oidc`, `token` or `off`; unset, every request is refused |
| `MFDK_API_TOKEN`, `MFDK_API_TOKEN_PREVIOUS` | `token`, and `oidc` when set: a bearer equal to either is `operator`; the chart sets them in `oidc` only with `auth.token` |
| `MFDK_OIDC_ISSUER`, `MFDK_OIDC_CLIENT_ID` | `oidc`: the issuer and this function's client |
| `MFDK_OIDC_ALLOWED_CLIENTS` | further clients whose tokens are taken, comma separated |
| `MFDK_OIDC_AGGREGATOR_AUDIENCE` | an audience that admits a token from any client |
| `MFDK_OIDC_AUDIENCE` | an audience every other token holds; unset, not checked |
| `MFDK_OIDC_ROLE_CLAIM` | the dotted path of the roles claim, `roles` by default |
| `MFDK_OIDC_ROLE_MAP` | a JSON object from claim value to role |
| `MFDK_OIDC_DEFAULT_ROLE` | the role of a token none of whose values maps; `none` or unset, no role |
| `MFDK_OIDC_TRUST` | a PEM file of CA certificates trusted beside the public roots |
| `MFDK_PUBLIC_ORIGIN` | `https://<host>`: serves browser sign-in |
| `MFDK_OIDC_CLIENT_SECRET`, `MFDK_OIDC_SCOPES` | sign-in: the client secret, the scopes (`openid`) |
| `MFDK_SESSION_KEYS` | sign-in: a directory of session keys, one file each, read every 10 s |

`off` makes every request the admin's, who does not hold `preempt`: a
request with `preempt: true` is refused 403. It logs `auth.off` at start,
sets `mfdk_auth_mode{mode="off"}`, which `MfdkAuthOff` alerts on, and
every answer carries `MFDK-Auth: off`. `/status` names the mode under
`auth.mode`, `none` when it is unset. A mode missing a variable it needs
refuses the start. Sign-in needs `MFDK_OIDC_CLIENT_SECRET`: a
public client, without a secret, is not supported.

### Bearer tokens

Only `Authorization: Bearer <token>` carries a token, and a request
that carries one is judged by it alone.

```text
header   alg RS*, PS*, ES256, ES384 or EdDSA; no crit; typ JWT or at+jwt
key      by kid from the issuer's JWKS; fetched on first use, for a kid
         not held or a signature that does not verify, and when no fetch
         ended within 10 min, requests waiting for a fetch under way;
         else in the background by a request that finds the last good
         answer 5 min old; at most once in 10 s
         a good answer replaces all keys: a key it lacks is refused
         a failed fetch, or one without a usable key, keeps the keys,
         for 1 h after the last good answer; then every token is refused
claims   no nonce, typ not ID; iss equal; exp and nbf within 60 s
         azp the client or an allowed one, then aud checked if set,
         else aud holding the aggregator audience
role     the role claim's values through the role map: the most powerful
         ranked role, else the default role; unranked roles such as
         preempt are kept beside it
```

Keys are fetched only while requests use them. A request that comes
within 10 min of the last fetch does not wait for the next one, so it can
still pass on a key the issuer removed since. A later one waits for a
fetch, 10 s at most when the issuer does not answer. If that fetch fails,
the keys held serve until they are 1 h old. A bearer refused for want
of keys answers 401 as any other; the log names the cause as
[`auth.no_keys`](observability.md#logs).

### Browser sign-in

A replica with `MFDK_PUBLIC_ORIGIN` answers these routes; the browser
holds no token, only cookies sealed with AES-256-GCM under the session
keys, so every replica holding the keys serves every step.

| Route | |
| --- | --- |
| `GET /auth/login?return=<path>` | `__Host-mfdk_login` (10 min) with state, nonce, PKCE verifier and the path, else `/`; 302 to the issuer |
| `GET /auth/callback` | state checked, code exchanged, ID token checked for the nonce; `__Host-mfdk_session`; 302 to the path |
| `GET /auth/session` | `{sub, name, role, ends, renewBy}`, `ends` and `renewBy` in Unix seconds; 401 signed out |
| `POST /auth/logout` | own origin only, else 403; the session revoked on this replica; 302 to the issuer's end of session |

The return path is taken only when it starts with one `/`, has at most
2048 bytes and holds nothing but letters, digits and
`._~!$&'()*+,;=:@/%?#-`, decoded.

The role comes from the access token. A session without a refresh token,
because the issuer gave none for `MFDK_OIDC_SCOPES` or the cookie would
pass 3800 bytes, is never renewed: it serves requests for 8 h from then
with the role it had, whatever the ID token's lifetime, and `renewBy` equals
`ends`. One with a refresh token serves requests until its ID token
expires, and `renewBy` lies 60 s before that. From then
`GET /auth/session` renews it with the refresh token and the role the
issuer holds now. While the issuer cannot be reached, or every token is
refused for want of its keys, it answers 200 with a new cookie, and under
that one the session serves requests for 15 minutes past the expiry;
without this call they get 401 from the expiry on. A renewal the issuer
refuses, as when another tab already used the refresh token, answers 200
with the session as it stands before the expiry, and ends the session
after it. A session ends by the issuer's refresh lifetime, else 12 h, and
at most 7 days after sign-in; one whose cookie passes 3800 bytes within those 15 minutes ends
with them. A replica remembers 65536 sessions signed out on it; another
replica stops a signed-out session once its renewal fails and its ID token
expired, one without a refresh token only at its end. To end every session
sooner, [replace the session key](chart.md#revoke-a-key).

A request by cookie that changes state needs an `Origin` equal to the
public origin, or without an `Origin`, `Sec-Fetch-Site: same-origin`.
Any other is answered 401.

### Audit

Every `POST` that passed its role and preempt checks leaves one
`audit` log record on the replica that received it, past the log rate
limit:
`target`, `id`, the HTTP `status`, the `outcome`, and the principal's
`issuer`, `subject`, `client` and `roles`. The outcome is what the
client was answered: the record's status or the problem's code, or
`abandoned` when the request ended before its answer, as when the
client went away. A command answered `not_applied` can still commit
([on a singleton](../concepts/reducer.md#what-a-singletons-answer-promises)).
`mfdk_audit_records_dropped_total` counts records stdout refused. A
request refused 401 or 403 is an `auth.refused` record instead, under
the event rate limit: its `method`, `target` and `status`, and the
principal's `issuer`, `subject` and `roles` when it has one. A `POST`
refused for its body, its schema or the in-flight limit leaves
neither. A `command` or `cancel` on the view stream leaves the records
its `POST` would.

A connection PATCH through the
[Connection API](../concepts/nmos.md#connection-api) leaves an `audit`
record for each port it changed or still can: `target` is the port's
`mfdk.is05.<sender|receiver>.<port>`, and the outcome `accepted`,
`scheduled` or `not_applied`.

A write applied over [IS-12](../concepts/nmos.md#is-12-writes), or
answered `not_applied`, leaves an `audit` record too, with the target
`mfdk.is12`, the subject `anonymous`, the `object` and the `property`. A
refused write or PATCH is an `nmos.write_refused` event instead.

## Records

| Field | Meaning |
| --- | --- |
| `id`, `name`, `status` | the command, and where it stands |
| `activation` | the requested activation and `activation_time`, the apply point |
| `late_by`, `restamps` | how late it was stamped, in ns, how often it was restamped |
| `reason` | why it failed or was voided |
| `idem` | the idempotency key it was sent under |
| `revision` | the log index of the entry that admitted it; in a record [made from a snapshot](../concepts/commands.md), of the one that moved it last, if any did |
| `cancellable_until` | its apply point less the lead it was stamped with: an estimate |

A command voided or cancelled before it applied is answered 200 with
its record, whose `status` says so.

### Waiting for the output

A command answered `applied` has changed the state; its tick may still
be to come. `POST /api/v1/commands/<name>?wait=observed` is answered once
the output flows consumers read hold a tick at or after its apply point.
The record in the answer then has one more member, `observed`:

| Answer | `observed` | Meaning |
| --- | --- | --- |
| 200 | `true` | every output switched on holds a tick that carries the command |
| 200 | `false` | voided or cancelled before it applied, as `status` says |
| 202 | `false` | still scheduled, answered without waiting; or applied, and no such tick within 2 s |
| 422, 503, ... | | refused as without `wait`, at once |

```mermaid
flowchart LR
  C[command applied] --> S{singleton?}
  S -- yes --> O[its lane committed the tick]
  S -- no --> M[the merged output flow on this node holds a valid tick]
  O --> A[200, observed true]
  M --> A
```

- A set reads the merged flow, under the output's own flow id, in the
  domain of the replica that received the request, so a replica that is
  withdrawn answers too, except for audio. Where no merge writes that
  flow, every wait ends in 202.
- Where the domain brings the merged flow to a node only while something
  there reads it, a node without a reader has no such flow. The wait does
  not ask for it, so a command that applied is always answered 202 with
  `observed` false there. Read `GET /api/v1/commands/{id}` for `applied`,
  and confirm the output on a node that reads it.
- A withheld tick does not count; the next one that is committed does, as
  it carries the state too. Withheld audio is zeros, which the flow does
  not mark, so an audio tick counts only if this replica committed it:
  on a withdrawn replica the wait for an audio output ends in 202.
- A set that loses its majority after the command committed withholds its
  ticks, so the wait ends in 202. Without a majority from the start the
  command is refused 503 `not_applied`.
- A command scheduled ahead is answered 202 at once, as without `wait`,
  so a request never holds its connection until an instant its sender
  chose. The same goes for `Prefer: respond-async` while the command has
  not applied. Resent under its key once it applied, it waits.
- A client that goes away ends the wait, not the command.
- A stream's `command` message takes no `wait`.
