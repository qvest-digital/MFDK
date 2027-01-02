# Golden rows and `mfdk bless`

A golden row pins what a function computes for one scenario: a hash per
output and a hash of the state after each command. Rows are recorded per
target triple, since identical results are claimed within one arch only.
A content change that is not paired with a version bump fails CI. A
running set of a function that keeps state cannot take a bump
[by an update](limits.md#which-updates-keep-the-output).

## The harness

`mfdk::test::Harness::<F>` runs `reduce`, `derive` and `process` over a
range of indices of the function's clock domain, for the function's own
tests. It opens no MXL domain, reads no clock and starts no RT thread.
It writes no row.

```rust
let mut h = Harness::<Gain>::with_config(config).input(SRC, Synth::IndexStamp);
h.command_at(96, cmd);
let run = h.run(0..480);
run.audio(OUT, 96); // the bytes of the tick that starts at index 96
```

`new()` takes the default parameters, `members` names a family's ports, and
`outcome`, `data` and `video` read a tick as `audio` does, whose bytes are
each channel's 32-bit floats, one channel after the other. In the MFDK
checkout, `cargo doc --locked --no-deps -p mfdk --features harness` writes the
full list to `target/doc/mfdk/test/`; without the feature it is missing.

- A command applies at the first tick that starts at or after its index,
  as in a [running function](../reference/declarations.md#function), and
  `reduce` gets that tick's first index. Commands that move to the same
  tick apply in the order given. A command after the start of the range's
  last tick is refused.
- An input is fed from a synth, or reads `Missing` on every tick. A synth
  never changes under its name; a changed generator gets a new name.
  `index-stamp@1` fills a data grain with the tick's index as
  little-endian `u64`s, and gives an event input one event holding the
  index. On an audio input, sample `n` of channel `c` holds
  `(n * (c + 1) mod 65536) / 65536 - 0.5` as a 32-bit float; on a v210
  input, every 10-bit value of line `l` in the grain at index `k` is
  `(k + l) mod 1024`. A function that ignores its input or skips a tick
  changes its hashes.
- The content code runs on threads under the tick threads' denormal
  mode, read back on each thread before its first call and after every
  call to `reduce`, `derive` and `process`.
- Data, event, audio and `video/v210` ports run. An audio input gets
  the channel count of its caps, planned at the scenario's parameters
  and members, else declared; a video input gets a
  progressive frame at its caps' frame size. An output takes the
  geometry its declaration gives at the parameters, or the frame of the
  input it follows. A tick of audio is the domain's block of samples on
  each channel, one channel after the other, all of it hashed; a video
  output's whole grain is hashed.
- Index math is the offline copy of libmxl's two conversions,
  `mfdk_time::Harness`. The module exists only with the `mfdk` feature
  `harness`, which a test's dev-dependency turns on.
  For a scaffolded function, keep the same `git` and `rev` as the main
  dependency. The path form below is for a local checkout:

  ```toml
  [dev-dependencies]
  mfdk = { path = "...", features = ["harness"] }
  ```

  A release build does not unify dev-dependency features, so the
  function's binary carries no copy of the index math.

## Scenarios and rows

A scenario is `tests/golden/<name>.json` in the function's crate:

```json
{
  "range": [0, 110],
  "config": {"grain_rate": {"numerator": 50, "denominator": 1}},
  "inputs": {"src": "index-stamp@1"},
  "commands": [{"at": 100, "jam": {"tc_frames": 180000}}]
}
```

`config` holds parameters that differ from their defaults, `members`
the port names configured for each family by family name, `inputs` a synth
per input, a family member by its port name, and `commands` each
command at an index within the range, with its arguments in the codec's
encoding. Only `range` is required; a part of another JSON type than
shown is refused. Members resolve as an instance's do,
so a family outside its cardinality or a name no family of its
direction takes is refused.

Its rows are `tests/golden/<name>.rows.json`, written only by
`mfdk bless` as a JSON array in key order. Each object occupies one
line, with a comma after every object except the last. Parse the
whole file. A row's key
is

| part | from |
|---|---|
| core content version | the MFDK's hashing and entry rules |
| compute version | `#[mfdk::function(compute_version = N)]` |
| state version | `#[mfdk(version = N)]` on the state |
| scenario | the file name |
| target triple | the binary that computed it |

An output's hash covers, per tick, the index, the outcome and, where
`process` took the grain, its bytes up to `maxBytes`. A row computed
under emulation carries `"emulated": true`. A version bump adds a row; a
merged row is never edited.

For native runs, `mfdk bless` and `mfdk check` add a `source` digest to
the result. It covers working files across the workspace, including
untracked and ignored inputs. A build script can read a new file
before it is staged. Keep scratch files outside the workspace or in
the Cargo build directory.

The digest excludes the build directory and generated `*.rows.json`
tables directly under `tests/golden`. It also excludes untracked
Cargo settings (`.cargo/config` and `.cargo/config.toml`), Python
bytecode caches and nested worktrees under `.claude/worktrees`.

The digest is SHA-256 of a compact JSON object mapping sorted relative
paths to SHA-256 digests. CRLF becomes LF only for UTF-8 without zero
bytes marked `text` by Git or Rust source (`.rs`) with no text attribute.
An explicit `-text` or `binary` in `.gitattributes` preserves the bytes
even for Rust files. Other inputs keep their exact bytes.
Older rows without `source` have unknown origin.

If two native runs with the same key and source disagree on an output
or state hash, `mfdk bless` exits 1 with `determinism_fault`, even for a
merged row. Fix the code. A version bump cannot fix a replay fault.

## Golden mode

The golden runner is the function's own binary, its release build, as
`<binary> --mfdk-golden <scenario> <out>`. It loads libmxl from
`/opt/mxl/lib/libmxl.so.1`, the path the function's image holds the
domain runtime at, and takes its index math from it. It writes the
scenario's row for its own triple to `<out>`, after three runs of the
same calls the harness makes:

The run calls no extension hook, so a device that a hook opens is not open.
A function whose `process` computes on a device needs that device, or a
stand-in that works there, wherever its rows are recorded or checked.

| run | range | threads | placement and timing | must equal the plain run's |
|---|---|---|---|---|
| plain | the scenario's | one | as allocated; each grain on a 4096-byte boundary | -- |
| perturbed | the scenario's | one per tick, running its commands, `derive` and `process` | inputs, outputs, state, parameters and the function's own value placed anew after an allocation whose size varies with the index; each grain 16 to 4080 bytes past a 4096-byte boundary, in steps of 16 that vary with the index; every fourth tick starts 1 ms late | output and state hashes |
| later start | its second half | one per tick | as perturbed | each shared tick's output digests, and the state hash |

At run time a grain is 16-byte aligned and nothing more is guaranteed:
the runtime's output scratch and held input copies are heap buffers of
bytes. A perturbed grain has that alignment and no more, so content that
depends on a grain's address below 64 bytes, such as where an aligned
split of the grain begins, differs there as well.

A video output's grain is not zeroed at run time: it holds what an
earlier tick left there. The plain run lends it zeroed; the perturbed and
later-start runs fill it with a byte that varies with the index, on each
tick whose outcome in the plain run is `Write`. That happens when
`process` first takes the grain in a tick; taking a video or data grain
again finds what was written so far. A `process` that leaves
part of such a grain unwritten therefore fails, a line's padding
included. The grain of any other tick is written INVALID or as a fill,
without the bytes `process` left, so it is lent zeroed.

The later start is what a joiner of a function of state class
`stateless` does: it starts from the state alone, so signal history in
`process` fails it. A function of class `unbounded` gets no later-start
run.

A run that differs, or a denormal mode that does not hold, fails with
exit 1. A panic in `reduce` is a fault, as on a replica: the run writes
no row and exits 2, naming the command's index (`reduce faulted on the
command at <index>`), and a test's harness run fails with the same line.
A debug build writes no row and exits 0 with `skip profile`.

| id | fails when |
|---|---|
| MFDK-DET-002 | native runs disagree for the same key and source, a perturbed or later-start run differs from the plain run, or the denormal mode does not hold |
| MFDK-GLD-001 | a committed row is missing or differs from the result; the line names the class |

## The bless flow

```mermaid
flowchart TD
  subgraph local[mfdk bless on the author's host]
    N[host triple: release binary, native] --> W[rows written to tests/golden]
    E[other triples: release binary under qemu-user, tagged emulated] --> W
  end
  W --> PR[push]
  subgraph ci[CI, each arch's cell]
    DR[native dry run of the cell's own triple] --> C{same as the committed rows, judged against the merge base?}
    C -- yes --> G[green]
    C -- no --> F[fail, naming the class]
    DR --> A[artifact golden-rows-triple]
  end
  PR --> ci
  A -. mfdk bless --from-ci .-> W
```

`mfdk bless [--arch host|all] [--dry-run] [--prune] [--from-ci <dir>]
[--base <ref>] [--manifest-path <Cargo.toml>]`:

- builds the crate's binary, the one `default-run` names where it has
  several, with `cargo build --release --target <triple>` for
  each triple of the descriptor's `platforms`, with no flags of its own,
  and refuses a build that compiles `mfdk-time` with the feature
  `harness`. The host's triple runs natively. With `--arch all`, the
  default, every other triple runs through the kernel's binfmt_misc
  emulator for its arch, with `QEMU_CPU=max`; that needs the triple's
  Rust target, a linker in `CARGO_TARGET_<TRIPLE>_LINKER`, a qemu-user
  registered with binfmt_misc, and `QEMU_LD_PREFIX` naming a sysroot of
  that arch with its glibc and libstdc++ and the domain runtime's libmxl
  under `opt/mxl/lib`. A line on stderr, `[<seconds> s] golden <triple>`,
  says when each triple starts;
- writes new rows and replaces this branch's own rows, and removes this
  branch's rows of a computed scenario and triple at versions the build
  no longer computes. Outside a determinism fault, a native result
  that differs from a row held at
  the merge base of `HEAD` and `--base` (default `origin/HEAD`, else
  `origin/main`, else the local `main`, which a line says; with none,
  `no_baseline`) is
  refused with exit 3: fix the code, or raise the compute or state
  version. An emulated result replaces only an emulated row of this
  branch; one that differs from a native or merged row is printed as a
  note and not written;
- `--dry-run` writes nothing into the tree. It reports faults and classifies
  other differences, leaves the native rows under
  `target/mfdk/golden/<triple>/<package>/` and exits 1 on any
  difference. It takes no `--prune` or `--from-ci`;
- `--from-ci <dir>` adopts the native rows of a CI run's artifacts, as
  `gh run download <run> -p 'golden-rows-*' -D <dir>` lays them out, for
  this package's scenarios on the triples the host cannot run natively.
  Download outside the workspace or under the Cargo target directory
  (for example, `target/ci` with the default Cargo settings). This keeps
  every package's artifacts out of both import and replay digests.
  The import replaces a missing, emulated or stale row of this branch, never a
  merged one or one with equal hashes, which keeps its tag. A fault or
  a missing or different source in the current matrix rejects the whole
  import;
- `--prune` removes rows whose scenario or triple the build no longer
  produces, merged ones too.

For a missing source digest, regenerate the artifacts with a CLI that
records digests. For a mismatch, check the revision and local edits.
The CLI lists untracked and ignored inputs as possible causes. Move
scratch files outside the workspace or under the Cargo target directory
and retry the same import. Commit intended inputs and run CI again.

A missing merge base, such as in a shallow clone, is an error with exit
2, `no_baseline`.

In CI each arch's cell runs `mfdk bless --dry-run --arch host` natively
for every example, in the distribution libmxl was built on, with that
arch's libmxl from the `domain-runtime` job at `/opt/mxl`.

## The three classes

These classes apply only after ruling out a determinism fault.

| class | the row | cleared by |
|---|---|---|
| missed bless | is missing; is this branch's and differs from a result of its kind; is this branch's at versions the build no longer computes; or its scenario or triple is no longer built | `mfdk bless`; `mfdk bless --prune` |
| emulation mismatch | is this branch's, tagged emulated, and differs from the native result | `mfdk bless --from-ci` |
| unintended change | is held at the merge base and differs from the native result, or was changed or removed in the tree | fixing the code, or a version bump |

A merged row passed a native dry run and is confirmed; its `emulated`
tag stays as a record of where it was first computed.
