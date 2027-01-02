---
name: mfdk-develop
description: Change an MFDK media function - its commands, parameters, state, outputs or computation - and bless its golden rows with `mfdk bless`. Use when asked to add, change or remove behaviour of a function built with the MFDK.
---

# mfdk-develop

To move a function that is not on the MFDK yet, follow the
[`mfdk-port`](https://github.com/qvest-digital/MFDK/blob/main/skills/mfdk-port/SKILL.md)
skill first; `mfdk skills sync --user` writes it to `~/.agents/skills`.

Links show `main`: read the page at the MFDK in use, the `rev` of `mfdk` in
`Cargo.toml` in place of `main`. A page that is not there yet, read at `main`.

## Where things go

| what | where |
|---|---|
| the computation | `compute/`: deterministic, its dependencies the allowlist, `compute/clippy.toml` what it may not call |
| the declaration: inputs, outputs, domains, profile | `describe` in `src/lib.rs` |
| the compute budget | `compute_us` in `describe`: the p99.99 per tick at the largest block, measured, as the soak of `mfdk check` does for a hard-rt domain; never an example's value |
| parameters | the `#[derive(mfdk::Parameters)]` struct |
| commands | the `#[derive(mfdk::Commands)]` enum; `reduce` applies them to the state |
| state | the `#[derive(mfdk::State)]` struct |
| a tick | `process`, which hands the work to `compute` |
| golden scenarios | `tests/golden/<scenario>.json`; their rows beside them |

The declaration attributes are in the MFDK's
`docs/reference/declarations.md`.

## An input

```rust
pub const SRC: In<Data> = In::new("src");
// in describe
d.input(SRC).formats(["video/smpte291"]).fill(Fill::None);
// in process
let (ins, mut outs) = t.split();
match ins.get(SRC) {
    Read::Ready(grain) | Read::Filled(grain) => { /* the grain's bytes */ }
    Read::Missing => { /* the read failed */ }
}
```

Feed it in `tests/no_alloc.rs` and in the golden scenario:
[Add an input](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/first-function.md#add-an-input).

## Versions

A content change takes a version bump, else `mfdk check` fails it
against the merge base (MFDK-GLD-001) or the last release
(MFDK-KEY-001, 002):

| changed | bump |
|---|---|
| what an output holds for the same inputs | `compute_version` in `#[mfdk::function(...)]` |
| the state after a command | `version` in `#[mfdk(...)]` on the state |

Give a new state field a default. Never remove, rename or retype a state field
or change its default: a running set cannot take it. The golden check finds a
removed field only where a row holds it away from its default, and raising the
state version silences the check, not the fault.
Declare a parameter `roll` only if its value never reaches an output.

Some changes cannot reach a running set by an update. It stops, and a new
installation interrupts the output and loses the commands
([Known limits](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/limits.md#which-updates-keep-the-output)):

- in an `unbounded` function, the class of `mfdk new`'s default template:
  a raised compute or state version, or another value of a `key` parameter;
- in any function: a command removed or changed, an input or output added,
  removed, renamed or reordered, another rate, block or depth, or another
  value of a `breaking` parameter.

Tell the user before making one. Make a value that changes on air a
command, not a parameter.

## The loop

```
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --locked
mfdk check
```

`mfdk check` runs the same clippy, and for a hard-rt domain one with the RT
deny list too.

Both `mfdk check` and `mfdk bless` load libmxl. Run them directly where
`mfdk` is on `PATH`, is the pinned MFDK's and finds libmxl; else in the
builder image the CI names, or at a pin between releases in a local one, by
[this `docker run`](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/check.md#in-the-builder-image).
The other arch's tests and goldens skip with reason `ci` on a host;
its CI cell runs them natively. A `ci` skip is no pass.

## Golden rows

A changed declaration fails `mfdk_descriptor_is_current`. This writes
the descriptor and the lock; read their diff before going on:

```
MFDK_BLESS=1 cargo test --locked
```

Then

```
mfdk bless --arch host
```

writes every golden row of this machine's arch that the merge base does
not hold; the other arch's rows come from CI, as below. In a builder with
both arches, `mfdk bless` writes both, the other one under emulation. A row the
merge base holds that now differs is never re-blessed: fix the code or
bump the version. Never edit or delete a row by hand.

- A row CI computes natively for the other arch that differs from the
  emulated one: with the user's OK, download the CI run's rows on the
  host, then bless from them. `<dir>` lies outside the workspace or under
  the Cargo target directory, such as `target/ci`: elsewhere it changes the
  source digest and the import is refused.

  ```
  gh run download <run> -p 'golden-rows-*' -D <dir>
  mfdk bless --from-ci <dir>
  ```

- A row whose scenario or triple the build no longer computes:

  ```
  mfdk bless --arch host --prune
  ```

Commit the descriptor, the lock and the rows with the change.

## Image and chart

With the builder and runtime images of step 5 of the
[install guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/install.md#5-start-a-function),
in the function's repository, `<name>` its name:

```
docker build -t <name>:local --build-arg BUILDER=mfdk-builder:host \
  --build-arg RUNTIME=mfdk-runtime:host .
docker run --rm <name>:local --mfdk-selfcheck
docker run --rm -v "$PWD:/w" -w /w -u "$(id -u):$(id -g)" -e HOME=/tmp \
  mfdk-builder:host mfdk-render --descriptor mfdk.descriptor.json \
  --image <name>:local --version 0.1.0 --out target/chart \
  --library /opt/mfdk/share/mfdk-chart
```

The self-check prints nothing and exits 0. To see the function read and write
flows without a cluster, follow
[Run a function on this machine](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/local.md).
The chart in `target/chart`
takes its values as
[Rendering a chart](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/chart.md#rendering-a-chart)
shows. To update a running instance, give each new image a tag of its own in
place of `local`: under the old name `helm upgrade` replaces no pod.

## Never

- Hand-edit `mfdk.descriptor.json`, `mfdk.lock.json`, a golden row or a
  skill.
- Resolve a provisional mark without the user's answer.
- Read `skip` as `pass`, or change code for an `error`.
