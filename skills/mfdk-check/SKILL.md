---
name: mfdk-check
description: Run an MFDK function's checks with `mfdk check`, read the report and fix what fails. Use when asked to check, test or verify a media function built with the MFDK, or when its `mfdk check` or CI job fails.
---

# mfdk-check

Links show `main`: read the page at the MFDK in use, the `rev` of `mfdk` in
`Cargo.toml` in place of `main`. A page that is not there yet, read at `main`.

Run at the repository root, directly where `mfdk` is on `PATH`, is the
pinned MFDK's and finds libmxl at `/opt/mxl`; else in the builder image the
CI names (`.github/workflows/ci.yml`; a pin between releases has a local
one), by
[this `docker run`](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/check.md#in-the-builder-image):

```
mfdk check --format json
```

Run no other build beside it: one can raise the p99.99 of the
[soak](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/check.md#rt-gates-and-budget).

The report is printed and written to `target/mfdk/check/report.json`.

| exit | meaning | next |
|---|---|---|
| 0 | no result failed or errored, and every `--require` step ran | done |
| 1 | a check failed | fix each `fail` |
| 2 | an error | report it; change no code for it |
| 3 | refused: the skills are not this `mfdk`'s | if `Cargo.toml` pins another MFDK commit than this `mfdk` is built from (the reason names it for a builder image's), run the `mfdk` of the pinned commit; else `mfdk skills sync`, then run again |

## Reading a result

Each result has a `step`, an `id`, a `triple`, a `status`, a one-line
`reason` and what was `expected` and `observed`.

- `pass`: done. The soak's can carry `finding: p99.99 above computeUs`: tell
  the user, and measure again on an idle host.
- `fail`: a change to the function. See the table below.
- `error`: the machine, a tool or the repository could not run the
  check. Never change the function's code for it. `no_baseline` is a
  history that is missing: a shallow clone takes `git fetch --unshallow`.
- `skip`: the check did not run. Never read it as a pass.
  - `ci`: the other arch's tests and goldens, which its own CI cell runs.
  - `provisional`: decisions left to the user; list them, decide none.
  - `not_requested`: `--kind` starts a scratch cluster. Check the
    cluster name before running it. `--require kind` also runs it.
  - `no_image`: check the named Dockerfile pin or image override.
  - `not_hard_rt`: a soft-rt pull domain, which the RT gates do not hold.
  - `no_harness`: a hard-rt function without `tests/no_alloc.rs`.
  - `no_toolchain`: RealtimeSanitizer's nightly is not installed; the
    builder image has it.
  - `build`, `first_release`, `not_declared`, `golden`: what the reason
    says.

| id | fail | fix |
|---|---|---|
| MFDK-LNT-001 | a clippy warning, or a call `compute/clippy.toml` denies | the code |
| MFDK-LNT-002 | a call the RT deny list denies in the library | the code; code that runs off RT allows the lint with a reason |
| MFDK-LNT-003 | a `libm` without `force-soft-floats`, or a `num-traits` with `std`, in the function's own graph | the dependency's features |
| MFDK-LNT-004 | a `describe` that branches on the target or a feature | the code |
| MFDK-PIN-001 | `Cargo.lock` off the BOM's content pins, or `mfdk` at another commit than the CLI's | the dependency, never `Cargo.lock` by hand |
| MFDK-DET-002 | two golden runs of one scenario differ | the nondeterminism in the code |
| MFDK-GLD-001 | a golden row missing, stale or changed | `mfdk-develop`'s golden rows |
| MFDK-KEY-001, 002 | an output or the state changed against the last release at the same versions | `mfdk-develop`'s versions |
| MFDK-KEY-003 | a released command's digest in `mfdk.lock.json` changed or the command is gone | restore the command; or, on the user's decision, mark the change breaking: a `!` in the pull request title, `mfdk check --breaking` locally. A running set then needs a new installation, which interrupts the output and loses the commands |

`findings` fail nothing: `host` names a change to the machine, which
needs the user's OK; `review` is for the reviewer.

`--require <step>` turns a step's skip into a failure, except a skip
for `ci`:

```
mfdk check --require decisions
```

## Rules

- Stop after three runs that end with the same failures, and report
  them to the user.
- Never edit `mfdk.descriptor.json`, `mfdk.lock.json`, a golden row or
  a skill by hand: `MFDK_BLESS=1 cargo test` writes the descriptor and
  the lock, `mfdk bless` the rows and `mfdk skills sync` the skills.
- A change outside the checkout, to the machine or a cluster, needs the
  user's OK.
