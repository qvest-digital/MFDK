# `mfdk check`

`mfdk check` runs a function's checks in one go and reports every
result. It runs in the function's checkout with cargo; its golden step
runs golden mode, which loads libmxl from `/opt/mxl`.

```
mfdk check [--kind] [--builder <image>] [--runtime <image>] [--require <step>]... [--format json] [--base <ref>] [--breaking]
           [--manifest-path <Cargo.toml>]
mfdk check --merge <report.json> <report.json>...
```

```mermaid
flowchart LR
  skills -- drift --> refused["fail, exit 3"]
  skills -- unusable metadata --> invalid["error, exit 2"]
  skills -- current --> env[environment] --> build[build]
  build -- host triple built --> unit[unit] --> golden[golden] --> keys[keys]
  build -- not built --> skipped["unit, golden, keys: skip build"]
  keys --> rt[rt] --> budget[budget] --> dec[decisions] --> kind["kind on request"]
  skipped --> rt
```

## In the builder image

The builder image holds `mfdk`, libmxl and the toolchains the steps need.
This uses the image under the name step 5 of
[Install](../guides/install.md#5-start-a-function) gives it. Run it in the
function's checkout; other `mfdk` and `cargo` commands take the place of
`mfdk check --format json`, such as `env MFDK_BLESS=1 cargo test --locked`. The published builder of a
[release](images.md#release), `ghcr.io/qvest-digital/mfdk-builder:<version>`,
takes the place of `mfdk-builder:host` for a function pinned at it.

```sh
docker run --rm -v "$PWD:/w" -w /w -e OWNER="$(id -u):$(id -g)" mfdk-builder:host sh -euc '
  git config --global --add safe.directory /w
  s=0 && "$@" || s=$?
  chown -R "$OWNER" /w
  exit $s' sh mfdk check --format json
```

A check leaves [several GB](../guides/install.md#5-start-a-function) in
`target/`. The container writes as root and hands the files over at its end.
After one that was killed, run the command again with `true` in place of
`mfdk check --format json`.

## Steps

| step | what it runs | ids |
|---|---|---|
| skills | compare the project skills and `.mfdk-skills.json` with the shipped set. Drift (`fail`) and unusable metadata (`error`) both stop the check. See [Recovery](skills.md#recovery). | MFDK-SKL-001 |
| environment | `Cargo.lock` holds each content pin of the BOM at its version and checksum and no other version of it, and an `mfdk` package. Only a CLI built with `MFDK_SOURCE_REV` checks that the git revision matches that value | MFDK-PIN-001 |
| build | `cargo build --release --locked --target <triple>` of the binary for every declared platform; `cargo clippy --workspace --all-targets --locked -- -D warnings`, which takes the compute crate's `clippy.toml`; per triple, the float math of the binary's graph with `mfdk`'s own dependencies pruned, at the features the build unifies; every `describe` of `impl Component` in the sources | MFDK-LNT-001, -003, -004 ([deny lists](../concepts/rt-setup.md)) |
| unit | `cargo test --workspace --locked` on the host, `mfdk_descriptor_is_current` included; a run of zero tests fails | |
| golden | the dry run of [`mfdk bless`](../concepts/goldens.md) for the host's triple, against the merge base with `--base` | MFDK-DET-002, MFDK-GLD-001 |
| keys | against the highest `vX.Y.Z` tag reachable from HEAD that does not point at HEAD: a golden row at a key that tag's rows hold, with other output hashes (001) or the same outputs and another state hash (002); a command of that tag's `mfdk.lock.json` whose digest changed or that is gone, unless the package's version is a major version over the tag's: a higher major version, or below 1.0.0 a higher minor version, the rule of a [release](release.md#change-from-the-previous-release) (003). A new command passes | MFDK-KEY-001..003 |
| rt | a hard-rt domain only, on the host: `cargo clippy --lib` with the RT deny list (`crates/mfdk-rt/clippy.toml`) as its configuration, which lints every crate of the function's workspace the library depends on, the compute crate among them; `cargo test --test no_alloc`, the harness `mfdk new` writes; the same on the nightly the builder image holds, built with RealtimeSanitizer; and the harness's ignored `soak`, built with `--release`, at the default and the smallest block | MFDK-LNT-002 ([deny lists](../concepts/rt-setup.md)) |
| budget | the descriptor's `computeUs` against the admission checks at every rate the function can be configured to, at the smallest and the largest block: the start-time check's refusals in its words, `depth_exceeds_one` and `compute_exceeds_half_tick` of a redundant `unbounded` component and `compute_exceeds_hold` of any redundant one; the latency and throughput bounds; and a donor's copy of the declared signal state. `review` findings name the [history](#history) the outputs need | |
| decisions | the descriptor's provisional marks: `skip` with reason `provisional`, naming each by JSON pointer, while one remains | MFDK-DEC-001 |
| kind | [Install and test the native image](#kind) on request | [Kind cases](kind.md#cases) |

`--breaking` marks the change breaking, so MFDK-KEY-003 passes a changed
or dropped command at the same version; a scaffold's CI passes it when
the pull request's title or a commit subject since the last `v*` tag
carries the `!` release-please bumps the major version for. A running
set still refuses the release: it takes a
[new installation](../concepts/limits.md#which-updates-keep-the-output).
Editing the pull request title reruns the check.

The golden step reads merged rows at the merge base of HEAD and
`--base`. Without `--base`, it tries `origin/HEAD`, then `origin/main`,
then local `main`, as `mfdk bless` does. A `review` finding names the
fallback. If none exists, the step reports `no_baseline` and suggests
`--base HEAD`. The check reads the
descriptor, lock and golden rows from the checkout.

In the scaffold, run `MFDK_BLESS=1 cargo test --locked` to update the
descriptor and lock. Then use the guide's `mfdk_bless --base HEAD`
helper to run `mfdk bless` in the builder and refresh the golden rows. See [Raise the
compute version](../guides/first-function.md#4-raise-the-compute-version),
which a running set may not take
[by an update](../concepts/limits.md#which-updates-keep-the-output).

The other declared triple's `unit` and `golden` results are `skip` with
reason `ci`: they run only natively, in the CI cell of that arch, and
`--merge` checks that cell's report passes them. Its build is `skip`
with reason `ci` too where this machine cannot build it: a toolchain
without its target, or the host builder, whose linker refuses the other
arch. `observed` says which, and that the CI cell of that triple builds
it. A first run off the builder where everything else passes exits 0.

## RT gates and budget

The harness `tests/no_alloc.rs` installs `mfdk::gate::Counting` as its
global allocator and asserts that `process`, run inside `gate::rt`,
allocates and frees nothing. Built with RealtimeSanitizer, `gate::rt` is
a nonblocking function, and a blocking call inside it aborts the test.
Its ignored test `soak` reads the file to write from `MFDK_SOAK` and the
blocks from `MFDK_SOAK_BLOCKS`, and writes a line per block: the block,
then the nanoseconds each tick's `process` took. Each line becomes a
`review` finding with the median and the p99.99 by nearest rank, against
`computeUs` scaled linearly from the largest block to that block. A
fresh scaffold's, on one machine:

```
process at block 1 over 100000 ticks: p50 30 ns, p99.99 260 ns, against computeUs scaled to the block, 100000 ns
```

The finding never fails the step. Of a p99.99 above the scaled figure it
says `above it`, and the soak's `pass` and the last line of the text output
name the block:

```
pass  rt x86_64-unknown-linux-gnu: the soak; finding: p99.99 above computeUs at block 1
exit 0; finding: p99.99 above computeUs at block 1; report /w/target/mfdk/check/report.json
```

In the JSON report the same words are in that result's `reason`. The times
are wall clock, so a tick that waited for a CPU counts the wait, and a busy
or stalling host raises p99.99 while the code is no slower. Measure again on an idle host: what the code takes stays. The
budget step reads only the declared figures.

### History

A flow's readable history is fixed when it is created, from the history
duration of its MXL domain, which the check cannot see. For a component
with outputs, the budget step writes a `review` finding per rate at the
smallest and the largest block. It holds two statements:

- the least duration, rounded up to 1 ms, that leaves the reference reader of
  [writing ahead](../concepts/scheduler.md#writing-ahead) its full margin. No
  start asks for it: with `timing.aheadMs` 0 the function starts on a shorter
  history, and a reader that lags is the sooner behind it.
- where the domain declares `ahead`, the least duration with which the
  function starts at `maxMs` ahead, and the most `timing.aheadMs` it starts
  with on libmxl's default of 200 ms, rounded down to 0.1 ms. Above that it
  [holds its start](../concepts/scheduler.md#writing-ahead) and writes
  nothing.

For the timecode example at 25p:

```
at rate 25/1 and block 1 a reader of the outputs has its full margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 240 ms; the function starts with timing.aheadMs 40 from 280 ms, and on libmxl's default of 200 ms with at most 0.0
```

A domain needs the longest duration of the rates it runs. It is set in
ns, as `urn:x-mxl:option:history_duration/v1.0` in the `options.json` at
the MXL domain's root, and a flow created before the change keeps its
history. A longer one takes more [memory](chart.md#pods). A finding never
fails the step. An input at a larger margin than the reference reader's,
such as one of an ordered merge, needs more. One whose flow is absent at the
first start is at two periods, 80 ms at 25p
([Margin floor](../concepts/verification.md#margin-floor)). With a compute of
2 ms that takes 172 ms readable: 200 ms leaves 160 ms, 240 ms leaves 200 ms.

## Kind

`--kind` runs the [kind runner](kind.md) on the host. `--require kind`
also runs it and fails on a missing image. Both need Docker, kind,
kubectl, Helm and `mfdk-kind` on PATH. Use the same MFDK checkout as
the function. From that checkout:

```sh
cargo install --locked --path crates/mfdk-kind
export MFDK_LIBRARY="$PWD/chart/mfdk-chart"
```

From the function directory, [check the cluster name](kind.md) first.
The runner deletes a leftover cluster of that name. With libmxl
installed on the host, run `mfdk check --kind`.

Docker builds the function from its Dockerfile. The CLI pulls missing
`BUILDER` and `RUNTIME` images. Override either with `--builder <image>`
or `--runtime <image>`. The report records both choices. For a witness,
the CLI loads the local [witness image](kind.md#running-it) of the MFDK's
version if present, whatever commit it was built from. Otherwise the
nodes need to pull it.

The runner checks node readiness, each offered mode, a descriptor
mismatch and [applicable replacement and configuration cases](kind.md#cases).
It saves evidence under `target/mfdk/check/kind` before teardown.
Each case contributes its status, observations and evidence paths to
the check report. The [function run](kind.md#releases-and-readiness)
uses a shared node directory and soft RT, and gives each input a flow
nobody writes. A missing or unexpected
case or a failed local image removal gives exit 2. A removal error
names the image and keeps the case results.
The other triple gets a `ci` skip for MFDK-KND-001.

## Results

Each result has a step, a check id or `null`, a triple or `null`, a
status, a one-line reason, and what was expected and observed.

| status | meaning |
|---|---|
| `pass` | the check held |
| `fail` | the check found something to change in the function |
| `skip` | the check did not run; `reason` says why |
| `error` | the check could not run: the machine, a tool or the repository, never the function's code |

| skip reason | when |
|---|---|
| `ci` | the other triple's native results, and its build where this machine cannot build it, which its own CI cell reports |
| `build` | the host's triple did not build |
| `first_release` | no `vX.Y.Z` tag below HEAD |
| `provisional` | a provisional mark remains |
| `not_declared` | the host's platform is not declared |
| `golden` | keys: the golden step computed no rows |
| `no_previous`, `emulation`, `mfdk_ci` | accepted by `--require` but never emitted by these steps |
| `not_requested` | add `--kind` to run the cluster checks |
| `no_image` | a builder or runtime image is absent and cannot be pulled |
| `not_hard_rt` | rt: the domain is soft-rt pull, which the RT gates do not hold |
| `no_harness` | rt: the function has no `tests/no_alloc.rs` |
| `no_toolchain` | rt: the nightly RealtimeSanitizer builds on is not installed; `observed` names it |

`error` with reason `no_baseline` is a history to compare with that is
missing: no merge base with `--base`, a shallow clone, or no git
repository.

Findings fail nothing. Each names who acts on it: `host`, a change to
the machine, such as no libmxl at `/opt/mxl/lib/libmxl.so.1` or a kernel
with no TAI offset; `review`, such as a merged golden row this branch
pruned, or the soak's time per tick.

Each step is named on stderr as it starts, after the seconds since the
first, such as `[412 s] unit`; the golden step with the triple. stdout
holds the results alone, at the end.

The report is written to `target/mfdk/check/report.json`, and printed
instead of the result lines with `--format json`.
`schemas/mfdk-check-report-v1.schema.json` is its JSON Schema.

## Exit codes

| exit | when |
|---|---|
| 0 | every result passed or skipped, and every `--require` step has a result and skipped only for an exempt reason |
| 1 | a step other than skills failed, or a `--require` step has no result or skipped for another reason |
| 2 | a step reports `error` (including an invalid skills manifest), or the package manifest names no package |
| 3 | the skills step reports `fail` for missing or changed skills or a missing or stale manifest |

The exempt skip reasons are `ci`, `no_previous`, `emulation` and
`mfdk_ci`; of those, this `mfdk`'s steps report only `ci`. So
`--require decisions` fails while a provisional mark remains,
`--require keys` fails before the first release, and `--require rt`
fails on a soft-rt pull domain, without the harness, and where the
nightly RealtimeSanitizer builds on is not installed.

## Merging the CI cells

`mfdk check --merge` reads one report per CI cell. Each result a report
skipped with reason `ci` counts only where another report has a `pass`
of the same step, id and triple. The merge takes the highest reported
exit code, treating a missing or invalid code as 2. An unmet CI skip
raises the exit code to at least 1.

## What it does not check

The skills step ignores files outside both the shipped set and the
manifest. The check also skips the host's RT grants and `/dev/shm`.
