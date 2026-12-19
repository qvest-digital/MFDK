# `mfdk new`

`mfdk new <name>` writes a function's repository from templates built
into the `mfdk` binary, blesses it and commits it once as the caller.
Blessing loads libmxl, so it runs where the domain runtime is at
`/opt/mxl`: [Start a function](../guides/install.md#5-start-a-function).

```
mfdk new <name> [--arch host|all] [--mfdk-path <checkout>]
```

```
name, git identity, empty ./<name>   checked first; nothing is written on a refusal
templates -> ./<name>/               the same bytes for the same name and pin
Cargo.lock                           the MFDK's own, settled by cargo
MFDK_BLESS=1 cargo test              the descriptor and the lock
mfdk skills sync                     the project skills, their link and manifest
git init, commit                     the base the golden rows bless against
mfdk bless --base HEAD               the rows, amended into that one commit
```

| exit | when |
|---|---|
| 0 | the repository is written and committed |
| 2 | an error: a name that is no DNS label, no MFDK to pin, a failed build or bless |
| 3 | refused: `git config user.name` or `user.email` unset, or `./<name>` exists and is not an empty directory |

A name is at most 40 characters of `a-z`, `0-9` and `-`, starts with a
letter and does not end in `-`; the crate takes it with `_` for `-`.
`--arch` is `bless`'s: `all`, the default, writes rows for both
triples, the other one's under emulation ([goldens](../concepts/goldens.md)).

## The pin

The scaffold depends on the MFDK by git at the commit the `mfdk` binary
was built from, which the build reads from `MFDK_SOURCE_REV`; a binary
built without it refuses unless `--mfdk-path` names a checkout, which
the scaffold then depends on by path. The commit also names the builder
image the scaffold's CI runs in; the MFDK publishes no builder image at a
commit yet, so until it does the repository variable `MFDK_BUILDER`
names the one to run in. The same holds for the runtime image the
`Dockerfile` builds on: until the MFDK publishes images, `BUILDER` and
`RUNTIME` name ones built from its `images/Dockerfile`, which
[Builder](images.md#builder) shows for a host of either arch.

The builder image carries `mfdk`, built from the commit the image is
built from, so `mfdk new` run there pins that commit.

The identity is git's configuration where `mfdk new` runs; the new
repository has no configuration of its own, so its commit takes the
same. A step that fails after the first file is written removes what
`mfdk new` wrote, so a rerun can write it.

## The scaffold

| path | what |
|---|---|
| `Cargo.toml` | the function crate and the workspace with `compute`, both default members, so a plain `cargo test` takes both |
| `src/lib.rs`, `src/main.rs` | a counter: one data output on a hard-rt domain at 50 grains per second, each grain the ticks processed plus an `offset` a command sets; the hard-rt host |
| `compute/` | the deterministic code the function crate calls, its dependencies the allowlist, `libm` pinned with software floats, and the MFDK's MFDK-LNT-001 list as its `clippy.toml` |
| `mfdk.descriptor.json`, `mfdk.lock.json` | blessed |
| `tests/golden/count.json` and its rows | one scenario with a command |
| `Dockerfile`, `.dockerignore` | the function's image: built in the builder image at the pin for the target platform, its binary given `cap_ipc_lock` and `cap_sys_nice`, on the runtime image at the pin; the build arguments `BUILDER` and `RUNTIME` name other images |
| `.github/workflows/ci.yml` | a native cell per arch in the builder image running fmt and [`mfdk check`](check.md), uploading its report and native golden rows, and a job merging the cells' reports |
| `.github/release-please-*.json`, `renovate.json` | release-please, tags `v<version>`, and Renovate |
| `rust-toolchain.toml` | the MFDK's toolchain |
| `.agents/skills/`, `.claude/skills`, `.mfdk-skills.json` | the project [skills](skills.md) of the `mfdk` that ran |

The profile offers the singleton, lockstep N and 2 + W by the booking's
`redundancy` keys, with the singleton as default and N = 3, and is
marked provisional: `Profile::per_booking(Mode::Lockstep).provisional()
.witness()`.
