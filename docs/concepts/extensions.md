# Extensions and devices

An extension is code the runtime runs around a function's ticks, outside
`process`: opening a device and a staging allocator for it. A device is a node resource a function requests. Both are
declared in `describe`, so they are fixed at build time.

```rust
d.device(Device::new("example.com/stub", 1));
d.extension(Extension::new("stubdev").not_content_affecting().hooks(&DEVICE));
```

`examples/stubdev` declares both: a stub device whose fault makes its
tick `Suspect`, and an extension whose hooks print their order.

## Hooks

`mfdk::ext::Hooks` has six hooks, each a no-op by default. The runtime
calls them off the tick threads, after the start checks and before RT
set-up. The ops listener is open by then: `/livez` answers 200,
`/startupz`, `/readyz` and `/metrics` 503.

```text
each phase for every extension, in registration order:
  configure(section)    checks its configuration; no side effects
  provision()           opens devices
  contribute(registry)  the staging hook
  start()               ready to serve the ticks
RT set-up, the MXL domain, the lane: ticks run
SIGTERM:
  drain(reason, budget) each extension in turn, beside the hand-over
the lane has stopped, and the drains have ended or run out of budget:
  stop()                each extension, the last registered first
a start that fails:
  stop()                each extension provisioned, the last first
```

The hooks run one at a time, each on a thread of its own, the drains on
one between them, so a device API that keeps state per thread cannot
carry it from one hook to the next. A hook and any thread it starts keep
SIGTERM, SIGINT and SIGHUP blocked; the runtime waits for them itself.
Each hook but `drain` has a deadline. One past it ends the start with
exit 78; a stop past it leaves that extension unstopped, the others
stop, and the process exits 78. A hook that panics exits 1, but a panic
in `drain` is only logged, and the drains not yet called are skipped.

A SIGTERM while the start is held calls `stop` alone. During the first read
of the inputs, up to 120 s, and while a set waits for its log, the process
then exits 0 even where a `stop` fails. In a later hold, such as for a
followed input, a failed `stop` gives the exit.

For a function with a hard-rt domain, [`mfdk check`](../reference/check.md)
lints the whole library with the RT deny list, the hooks included, though
they may lock, wait and print. Put
this on the `impl Hooks` and on each item only the hooks use, never on the
crate, which would open `process` too:

```rust
#[allow(
    clippy::disallowed_macros,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "off the tick threads"
)]
```

| hook | deadline |
|---|---|
| `configure` | 1 s |
| `provision` | 30 s |
| `contribute` | 1 s |
| `start` | 10 s |
| `stop` | 5 s |

The drains share one budget, `T_drain`, 20 s; each gets what is left of
it. A drain that runs past it is logged and goes on while the stops run;
the drains not yet called are skipped.
`configure` receives its section as JSON text: `{}`, until a
configuration source fills it.

## Contributions

`contribute` receives a `Registry` for its extension. Its
`staging(alloc)` installs the staging-pool allocation hook. Every grain
writer of a domain above depth 1 takes one staging buffer from it, at
the length of the output's grain. A process has one hook:
a second, from the same extension or another, exits 78. Extensions
export no metric series.

## Content

An extension that changes content enters the compatibility key by name
and by its pin in the lock: the version it declares and, for a Cargo
package, the checksum or git commit `Cargo.lock` records.
`package(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))` in the
extension's own crate declares both; `version(v)` declares a version
alone. The version must change whenever the content the extension
computes changes, since replicas of equal pins run as peers. A running
set of a function that keeps state cannot take the new version [by an
update](limits.md#which-updates-keep-the-output). A path package has no
checksum or commit, so a change to its code under the same version keeps
the key. A content-affecting extension that declares no version refuses
the start with exit 78. `not_content_affecting()` declares one that
changes no content.

## Devices

`Device::new(resource, count)` declares `count` of the node resource
`resource`, which the chart carries, with an optional backend: an
accelerator's kind and arch, or a bitstream's digest. The backend enters
the compatibility key.

A device fault during a tick is local to the replica that sees it:
`process` returns `Outcome::Suspect(reason)`. A device missing at start
is reported by `provision`, never worked around on the CPU:

| `provision` returns | exit |
|---|---|
| `Absent::MayAppear(why)`: the device may appear later | 75 |
| `Absent::Unmet(why)`: the node cannot meet the declaration | 78 |

The message is `extension <name>: provision: <why>`.

## From C

`mfdk_d_device` and `mfdk_d_extension` declare both from C:
[C ABI](../reference/c-abi.md#devices-and-extensions).
