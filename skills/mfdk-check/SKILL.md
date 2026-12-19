---
name: mfdk-check
description: Run an MFDK function's checks with `mfdk check`, read the report and fix what fails. Use when asked to check, test or verify a media function built with the MFDK, or when its `mfdk check` or CI job fails.
---

# mfdk-check

Run at the repository root, in the builder image the CI names
(`.github/workflows/ci.yml`):

```
mfdk check --format json
```

The report is printed and written to `target/mfdk/check/report.json`.

| exit | meaning | next |
|---|---|---|
| 0 | no result failed or errored, and every `--require` step ran | done |
| 1 | a check failed | fix each `fail` |
| 2 | an error | report it; change no code for it |
| 3 | refused: the skills are not this `mfdk`'s | `mfdk skills sync`, then run again |

## Reading a result

Each result has a `step`, an `id`, a `triple`, a `status`, a one-line
`reason` and what was `expected` and `observed`.

- `pass`: done.
- `fail`: a change to the function. See the table below.
- `error`: the machine, a tool or the repository could not run the
  check. Never change the function's code for it. `no_baseline` is a
  history that is missing: a shallow clone takes `git fetch --unshallow`.
- `skip`: the check did not run. Never read it as a pass.
  - `ci`: the other arch's tests and goldens, which its own CI cell runs.
  - `provisional`: decisions left to the user; list them, decide none.
  - `not_built`: a step this `mfdk` has no code for.
  - `opt_in`: the kind step, which runs only with `--kind`.
  - `build`, `first_release`, `not_declared`, `no_tool`:
    what the reason says.

| id | fail | fix |
|---|---|---|
| MFDK-LNT-001 | a clippy warning, or a call `compute/clippy.toml` denies | the code |
| MFDK-LNT-003 | a `libm` without `force-soft-floats`, or a `num-traits` with `std`, in the function's own graph | the dependency's features |
| MFDK-LNT-004 | a `describe` that branches on the target or a feature | the code |
| MFDK-PIN-001 | `Cargo.lock` off the BOM's content pins, or `mfdk` at another commit than the CLI's | the dependency, never `Cargo.lock` by hand |
| MFDK-DET-002 | two golden runs of one scenario differ | the nondeterminism in the code |
| MFDK-GLD-001 | a golden row missing, stale or changed | `mfdk-develop`'s golden rows |
| MFDK-KEY-001, 002 | an output or the state changed against the last release at the same versions | `mfdk-develop`'s versions |
| MFDK-KND-001 | the function's cold install did not turn ready | the code or the descriptor, from the evidence under `target/mfdk/check/kind/` |
| MFDK-KEY-003 | a released command's digest in `mfdk.lock.json` changed or the command is gone | restore the command, or ask the user |

`findings` fail nothing: `host` names a change to the machine, which
needs the user's OK; `review` is for the reviewer.

`--require <step>` turns a step's skip into a failure, except a skip
for `ci`:

```
mfdk check --require decisions
```

## Kind

```
mfdk check --kind
```

installs the function on a kind cluster of its own, in the first mode
it offers, and removes the cluster after. It starts containers on this
machine's Docker and pulls the builder and runtime images the
function's `Dockerfile` names when they are absent, so it needs the
user's OK.

## Rules

- Stop after three runs that end with the same failures, and report
  them to the user.
- Never edit `mfdk.descriptor.json`, `mfdk.lock.json`, a golden row or
  a skill by hand: `mfdk bless` and `mfdk skills sync` write them.
- A change outside the checkout, to the machine or a cluster, needs the
  user's OK.
