# `mfdk check`

`mfdk check` runs a function's checks in one go and reports every
result. It runs in the function's checkout with cargo; its golden step
runs golden mode, which loads libmxl from `/opt/mxl`.

```
mfdk check [--require <step>]... [--format json] [--base <ref>]
           [--kind] [--builder <image>] [--runtime <image>]
           [--manifest-path <Cargo.toml>]
mfdk check --merge <report.json> <report.json>...
```

```mermaid
flowchart LR
  skills -- off the pin --> refused["exit 3"]
  skills -- current --> env[environment] --> build[build]
  build -- host triple built --> unit[unit] --> golden[golden] --> keys[keys]
  build -- not built --> skipped["unit, golden, keys: skip build"]
  keys --> nb["rt, budget: skip not_built"] --> dec[decisions] --> kind["kind: with --kind,<br/>else skip opt_in"]
  skipped --> nb
```

## Steps

| step | what it runs | ids |
|---|---|---|
| skills | the project skills and `.mfdk-skills.json` are the ones this `mfdk` ships, else the check refuses and runs no other step ([skills](skills.md)) | MFDK-SKL-001 |
| environment | `Cargo.lock` holds each content pin of the BOM at its version and checksum and no other version of it, and an `mfdk` package; one pinned by git is at the commit this `mfdk` was built from | MFDK-PIN-001 |
| build | `cargo build --release --locked --target <triple>` of the binary for every declared platform; `cargo clippy --workspace --all-targets --locked -- -D warnings`, which takes the compute crate's `clippy.toml`; per triple, the float math of the binary's graph with `mfdk`'s own dependencies pruned, at the features the build unifies; every `describe` of `impl Component` in the sources | MFDK-LNT-001, -003, -004 ([deny lists](../concepts/rt-setup.md)) |
| unit | `cargo test --workspace --locked` on the host, `mfdk_descriptor_is_current` included; a run of zero tests fails | |
| golden | the dry run of [`mfdk bless`](../concepts/goldens.md) for the host's triple, against the merge base with `--base` | MFDK-DET-002, MFDK-GLD-001 |
| keys | against the highest `vX.Y.Z` tag reachable from HEAD that does not point at HEAD: a golden row at a key that tag's rows hold, with other output hashes (001) or the same outputs and another state hash (002); a command of that tag's `mfdk.lock.json` whose digest changed or that is gone (003). A new command passes | MFDK-KEY-001..003 |
| rt | not run: `skip` with reason `not_built`. No no-allocation test, RealtimeSanitizer or measured `process` time | |
| budget | not run: `skip` with reason `not_built`. No measured compute time against `compute_us`; the admission check of the declared figure fails `describe`, so the descriptor test | |
| decisions | the descriptor's provisional marks: `skip` with reason `provisional`, naming each by JSON pointer, while one remains | MFDK-DEC-001 |
| kind | with `--kind` or `--require kind`, a kind cluster of its own and a cold install of the function on it, [below](#kind); else `skip` with reason `opt_in` | MFDK-KND-001 |

`--base` is the ref whose merge base with HEAD holds the merged rows,
as for `mfdk bless`: by default `origin/HEAD`; else `origin/main`, for
a remote that names no default branch; else the local `main`, as in a
fresh scaffold with no remote. A `review` finding names a fallback. With neither, the golden step is
an error, `no_baseline`, naming `--base HEAD`. The descriptor, the lock
and the golden rows are read from the checkout; `mfdk bless` writes them.

The other declared triple's `unit` and `golden` results are `skip` with
reason `ci`: they run only natively, in the CI cell of that arch, and
`--merge` checks that cell's report passes them. Its build is `skip`
with reason `ci` too where this machine cannot build it: a toolchain
without its target, or the host builder, whose linker refuses the other
arch. `observed` says which, and that the CI cell of that triple builds
it. A first run off the builder where everything else passes exits 0.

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
| `not_built` | a step this `mfdk` has no code for |
| `opt_in` | kind: no `--kind` and no `--require kind` |
| `no_tool` | kind: docker, kind, helm or kubectl is not on `PATH`; the reason names it |

`error` with reason `no_baseline` is a history to compare with that is
missing: no merge base with `--base`, a shallow clone, or no git
repository.

Findings fail nothing. Each names who acts on it: `host`, a change to
the machine, such as no libmxl at `/opt/mxl/lib/libmxl.so.1` or a kernel
with no TAI offset; `review`, such as a merged golden row this branch
pruned.

The report is written to `target/mfdk/check/report.json`, and printed
instead of the result lines with `--format json`.
`schemas/mfdk-check-report-v1.schema.json` is its JSON Schema.

## Exit codes

| exit | when |
|---|---|
| 0 | every result passed or skipped, and every `--require` step has a result and skipped only for an exempt reason |
| 1 | a result failed, or a `--require` step has no result or skipped for another reason |
| 2 | a result is `error`, or the manifest names no package; this outranks 1 |
| 3 | refused: the skills are not this `mfdk`'s; `mfdk skills sync` writes them |

The exempt skip reasons are `ci`, `no_previous`, `emulation` and
`mfdk_ci`. So `--require decisions` fails while a provisional mark
remains, `--require keys` fails before the first release, and
`--require rt` or `budget` always fails, and `--require kind` fails
where the kind step cannot run.

## Kind

With `--kind` or `--require kind`, the kind step runs MFDK-KND-001 of
[kind.md](kind.md) on the host's arch, and as its function part a cold
install of the function in the first mode it offers, from the charts
the registry serves, which passes once its handle is ready within
300 s. The other arch's is `skip` with reason `ci`. MFDK-RED-009 and
the other replica cases run in the MFDK's own CI only.

The host builder carries every tool the step runs. On the function
[images.md](images.md#builder) scaffolds, from its directory, with the
host's Docker and the images that walkthrough builds:

```sh
docker run --rm --network host -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$PWD:/w" -w /w mfdk-builder:host \
  mfdk check --kind --builder mfdk-builder:host --runtime mfdk-runtime:host
```

The `builder` CI job runs it on each arch with `--require kind`. No
builder or runtime image is published before the MFDK's first release,
so until then a function repository's CI cannot run the step.

```mermaid
flowchart LR
  img["docker buildx build<br/>the function's Dockerfile<br/>on its BUILDER and RUNTIME"] --> up["kind cluster<br/>a worker per voter"]
  up --> mxl["mxl-k8s chart<br/>at its defaults"]
  up --> reg["registry on 127.0.0.1"]
  reg --> charts["library chart pushed,<br/>pulled into the rendered chart,<br/>pushed and pulled back"]
  mxl --> cases["MFDK-KND-001<br/>cold install, handle ready"]
  charts --> cases
  cases --> down["cluster and registry removed"]
```

- The image is built from the checkout's `Dockerfile` with `docker
  buildx build --builder default`, on the `BUILDER` and `RUNTIME` its
  `ARG` lines name, which Docker pulls when they are absent, or on the
  images `--builder` and `--runtime` name. MFDK-KND-001's observed text
  says where each came from. A function that pins the MFDK by path
  builds no image: its `Dockerfile` copies the checkout alone.
- mxl-k8s is installed from
  `oci://ghcr.io/qvest-digital/mxl-k8s/charts/mxl-k8s` at the version
  `mfdk check` pins, with its values at their defaults. The install
  mounts the node's MXL domain, `/run/mxl/domain`, which mxl-k8s's
  agent and gateway keep, by host path, as MFDK-KND-001's expected text
  says. The chart's CSI volume, `mxl.csi.enabled`, is not exercised.
- A function with a hard-rt domain is installed with `rt.mode: none`,
  since a kind node grants no hard-rt capabilities, and MFDK-KND-001's
  reason says so.
- A lock on `target/mfdk/check/kind/lock` holds for the run, so a
  second run in the same target directory fails as `error`. A cluster
  or registry of the checkout's name found under the lock is an
  interrupted run's; the run removes it, and at its end removes what it
  started.
- The evidence of a failing case is under `target/mfdk/check/kind/`.

## Merging the CI cells

`mfdk check --merge` reads one report per CI cell. Each result a report
skipped with reason `ci` counts only where another report has a `pass`
of the same step, id and triple. It exits 1 on one that none has, and
with the highest exit code of the reports otherwise.

## What it does not check

Besides the steps reported `not_built`: the host's RT grants and
`/dev/shm`, and, in the kind step, hard-rt scheduling.
