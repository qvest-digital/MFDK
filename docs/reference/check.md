# `mfdk check`

`mfdk check` runs a function's checks in one go and reports every
result. It runs in the function's checkout with cargo; its golden step
runs golden mode, which loads libmxl from `/opt/mxl`.

```
mfdk check [--require <step>]... [--format json] [--base <ref>] [--breaking]
           [--manifest-path <Cargo.toml>]
mfdk check --merge <report.json> <report.json>...
```

```mermaid
flowchart LR
  skills -- off the pin --> refused["exit 3"]
  skills -- current --> env[environment] --> build[build]
  build -- host triple built --> unit[unit] --> golden[golden] --> keys[keys]
  build -- not built --> skipped["unit, golden, keys: skip build"]
  keys --> nb["rt, budget: skip not_built"] --> dec[decisions] --> kind["kind: skip not_built"]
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
| keys | against the highest `vX.Y.Z` tag reachable from HEAD that does not point at HEAD: a golden row at a key that tag's rows hold, with other output hashes (001) or the same outputs and another state hash (002); a command of that tag's `mfdk.lock.json` whose digest changed or that is gone, unless the package's version is a major version over the tag's: a higher major version, or below 1.0.0 a higher minor version, the rule of a [release](release.md#change-from-the-previous-release) (003). A new command passes | MFDK-KEY-001..003 |
| rt | not run: `skip` with reason `not_built`. No no-allocation test, RealtimeSanitizer or measured `process` time | |
| budget | not run: `skip` with reason `not_built`. No measured compute time against `compute_us`; the admission check of the declared figure fails `describe`, so the descriptor test | |
| decisions | the descriptor's provisional marks: `skip` with reason `provisional`, naming each by JSON pointer, while one remains | MFDK-DEC-001 |
| kind | not run: `skip` with reason `not_built`. No kind suite | |

`--breaking` marks the change breaking, so MFDK-KEY-003 passes a changed
or dropped command at the same version; a scaffold's CI passes it when
the pull request's title or a commit subject since the last `v*` tag
carries the `!` release-please bumps the major version for.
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
compute version](../guides/first-function.md#4-raise-the-compute-version).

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
| `no_previous`, `emulation`, `mfdk_ci` | accepted by `--require` but never emitted by these steps |
| `not_built` | a step this `mfdk` has no code for |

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
`mfdk_ci`; of those, this `mfdk`'s steps report only `ci`. So
`--require decisions` fails while a provisional mark remains,
`--require keys` fails before the first release, and `--require rt`,
`budget` or `kind` always fails.

## Merging the CI cells

`mfdk check --merge` reads one report per CI cell. Each result a report
skipped with reason `ci` counts only where another report has a `pass`
of the same step, id and triple. It exits 1 on one that none has, and
with the highest exit code of the reports otherwise.

## What it does not check

The command also leaves skills in `.agents/skills/` that this `mfdk`
does not ship, the host's RT grants and `/dev/shm` unchecked.
