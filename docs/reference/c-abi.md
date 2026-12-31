# C ABI

`crates/mfdk-c` builds the C ABI: the header `include/mfdk.h` and the
shared library `libmfdk.so.0`. A C function fills one `mfdk_function`
with its callbacks, and the library runs it on the Rust core as it runs
a Rust function: the same descriptor, runtime, golden mode and checks.
Nothing of the core is written again in C.

```mermaid
flowchart LR
    main["C main"] -->|mfdk_runtime_create| decl["describe -> declaration"]
    decl --> rt["mfdk_runtime_run: the Rust runtime"]
    rt -->|reduce, derive| apply["C reduce / derive on C structs"]
    rt -->|process or process_pull| tick["C process: mfdk_tick_* calls"]
```

## Declaring

`describe` calls `mfdk_d_*` once for each part of the declaration:
`mfdk_d_function` for the name and compute version, then the profile,
domains, inputs, outputs, parameters, state and commands. Parameters,
state and command arguments are plain C structs, each described by a
table of `mfdk_field`, one entry per member with its type, `offsetof`,
default and change class. A nested struct is an `MFDK_T_STRUCT` entry
with its own table and a type name.

| `mfdk_type` | vocabulary type | C member |
|---|---|---|
| `MFDK_T_BOOL` | `bool` | `bool` |
| `MFDK_T_U8` ... `MFDK_T_I64` | `u8` ... `i64`, with an optional range | `uint8_t` ... `int64_t` |
| `MFDK_T_IDX` | `idx` | `uint64_t` |
| `MFDK_T_RATIONAL` | `rational` | `mfdk_rational` |
| `MFDK_T_STRUCT` | a named struct | a nested struct |

`mfdk_d_nmos_worker` declares an
[IS-12 worker](../concepts/nmos.md#is-12-device-model) by role.
`libmfdk.so` embeds the AMWA models the IS-12 device model answers from;
their licence and notice are installed as
`share/doc/mfdk/nmos-models-LICENSE` and `nmos-models-NOTICE`.

`mfdk_input_desc` and `mfdk_output_desc` accept optional
`group` and `role` strings for [port groups](../concepts/nmos.md#port-groups-and-receiver-capabilities).
For audio or video inputs, `cap_formats` with `ncap_formats` selects
a subset of `formats`. Set both `max_width` and `max_height` for video
or `channels` for audio. The frame is a maximum, the channel count
exact; zero takes any.

`mfdk_d_domain_ahead_ms` declares how far ahead of the
clock a domain declared before may write at most
([timing keys](descriptor.md#timing-keys)).

A port with `MFDK_FILL_CONSTANT` takes its fill from the `constant`
callback of `mfdk_function`. It gets the port, whether it
is an output, and the configuration, and writes the content with
`mfdk_buf_set`:

| port | content |
|---|---|
| video output | one whole grain of its flow |
| data output | `max_bytes` bytes, 4096 where that is 0 |
| input | the bytes `process` reads |

A data output's `max_bytes` is the length every grain commits, not only a
bound ([Length of a data grain](descriptor.md#length-of-a-data-grain)).

The callback is pure and gives the same bytes on every replica. The
runtime calls it on the main thread before the first tick, after the
extensions started, so other threads may exist. It calls it again for an
output each time it builds the lane again. A function without the
callback is refused with `MFDK_ERR_DESCRIBE`. Another status than
`MFDK_OK` discards the content and is logged as `c_abi.refused`. No
content, or another length for an output,
[refuses the lane](../concepts/mxl-io.md#input-state-and-source): the
process exits, or, where an output follows an input's geometry, holds its
start and builds the lane again.

`mfdk_d_ui` names a directory of the image as the
function's [own UI](http-api.md#a-functions-own-ui), and its
Content-Security-Policy or NULL for the default.

`mfdk_d_signal_state` gives `process` a block of bytes, zero at start,
that it keeps across ticks. With `mfdk_d_state_class(d,
MFDK_STATE_UNBOUNDED)` a joining replica is handed those bytes from one
in the set, so they hold no pointers; an unbounded function has no
soft-rt pull domain.

`mfdk_describe_json` returns the descriptor's canonical bytes, or the
reason a declaration is refused. A C declaration is held to the
[rules](descriptor.md) of a Rust one, its commands' names, keys and
`max_ahead_ms` included. `tests/c/tcgen.c` declares the
timecode generator of `examples/timecode` in C, and its descriptor
equals the committed one byte for byte. Run through C `reduce`, `derive`
and `process` in the offline harness, it computes the Rust generator's
golden rows.

## Devices and extensions

`mfdk_d_device` declares a device with an `mfdk_device_desc`: the node
resource, the count and a backend, `MFDK_BACKEND_ACCELERATOR` with kind
and arch or `MFDK_BACKEND_BITSTREAM` with a digest. `memory_mib` is
reserved: another value than 0 is refused.

`mfdk_d_extension` registers an `mfdk_ext_v1`, a static table of the
extension's name, `MFDK_EXT_CONTENT_AFFECTING` or not, the ABI it was
built at, its hooks, any of which may be NULL, and, from minor 4, its
`version`. Another ABI major or a newer minor is `MFDK_ERR_ABI`. The
lock pins the version and the compatibility key carries it, so it must
change whenever the content the extension computes changes; a
content-affecting extension with a NULL version refuses the start with
exit 78. The runtime calls the hooks as it calls a
Rust extension's ([Extensions and devices](../concepts/extensions.md)):

| hook | answers |
|---|---|
| `configure(user, section_json, reason)` | `MFDK_OK`, or a refusal with its reason |
| `provision(user, reason)` | `MFDK_OK`, `MFDK_ABSENT_LATER` (exit 75) or `MFDK_ABSENT_UNMET` (exit 78) |
| `contribute(user, registry)` | `mfdk_reg_staging` |
| `start(user, reason)` | `MFDK_OK`, or a refusal with its reason |
| `drain(user, reason, budget_ns)` | |
| `stop(user)` | |

`mfdk_reg_staging(r, alloc, release, user)` installs the staging hook:
`alloc` returns `len` zeroed bytes or NULL, and `release` takes them
back when the writer drops them.

## Running

`mfdk_runtime_create` checks the ABI version, declares the function and
blocks SIGTERM, SIGINT and SIGHUP. It also ignores SIGPIPE while its
action is the default, as a Rust program's start-up does, so a write to a
peer that has closed fails instead of ending the process; an action the
program set stays. An ignored SIGPIPE stays ignored across exec: children
a C function starts with fork and exec, `posix_spawn` or `system` inherit
it, unlike those of Rust's `Command`. `mfdk_runtime_run` runs the runtime
with the process's command line and returns its exit code, so
`--mfdk-describe` prints the descriptor and `--mfdk-selfcheck` runs the
image self-check as for a Rust function.
`mfdk_runtime_request_stop` sends the process SIGTERM, which the runtime
takes as its stop. One runtime exists per process.

A domain's execution is the `exec` of its `mfdk_domain_desc`:
`MFDK_EXEC_HARD_RT`, `MFDK_EXEC_SOFT_RT_PULL`, `MFDK_EXEC_CONTROL`, or
`MFDK_EXEC_DEFAULT`, which is soft-rt pull for a tick of 10 ms or more
and hard-rt below ([Defaults](descriptor.md#defaults)).
`mfdk_runtime_run` runs a hard-rt domain and `mfdk_runtime_run_pull`
a soft-rt-pull one. Each refuses the other execution before anything
runs, naming the call that runs it, unless it prints the descriptor or
runs golden mode. `mfdk_runtime_create` refuses a control domain, one
declared `MFDK_EXEC_CONTROL`, which no runtime call runs. Each reason is
logged as `c_abi.refused`.

The codes `reduce` rejects a command with are a fixed set: the library
keeps each distinct one for the life of the process, so a code never
carries a value of the command.

`process` reaches each port by the call for its kind; a port of another
kind is `MFDK_ERR_PORT`.

| port kind | input | output |
|---|---|---|
| video, data | `mfdk_tick_input`: the grain and, for video, its flow's `width` and `height` | `mfdk_tick_output`: the grain and, for video, its flow's `width` and `height` |
| audio | `mfdk_tick_input_samples`: one channel, in two parts | `mfdk_tick_output_samples`: one channel, in two parts |
| event | `mfdk_tick_input_events`, `mfdk_tick_input_event`: the count, then each event | `mfdk_tick_output_event`: appends one event |

An event output `process` wrote nothing to carries an empty envelope.
`mfdk_tick_signal` returns the signal state. A `process` that returns
`MFDK_SUSPECT` names the reason with `mfdk_tick_suspect`, a string of
static storage duration. Under `MFDK_STATE_UNBOUNDED` the signal state can
be zero again while the function runs:
[A reset of the memory](../concepts/commit-and-withhold.md#a-reset-of-the-memory).

A function whose domain is soft-rt pull runs its own loop:
`mfdk_runtime_run_pull` calls `body` on the pull thread, and `body`
drives each tick. Such a function may set `process_pull`,
which `mfdk_pull_run`, golden mode and the offline harness then call in
place of `process`. `MFDK_NONBLOCKING` does not mark it, so it may wait,
such as for a device; the tick calls it makes stay nonblocking.
A function with `process_pull` and a domain not declared
`MFDK_EXEC_SOFT_RT_PULL`, `MFDK_EXEC_DEFAULT` included, is refused with
`MFDK_ERR_DESCRIBE`.

```mermaid
sequenceDiagram
    participant body as C body
    participant lib as libmfdk
    loop until MFDK_STOPPED
        body->>lib: mfdk_pull_next
        alt run
            body->>lib: mfdk_pull_run (process)
            body->>lib: mfdk_pull_commit
        else leave unrun
            body->>lib: mfdk_pull_withhold
        end
    end
    body-->>lib: return MFDK_OK
```

`mfdk_pull_withhold` leaves the tick to the clock thread, which
withholds it; a tick that ran is committed. Leave a tick unrun only if
`process` carries nothing from tick to tick; otherwise run it
late. The ABI has no calls for command UI hints or
[secrets](../concepts/runtime.md#secrets) in a declaration.

The `effect` of an `mfdk_command_desc` is `MFDK_EFFECT_SET` or, for a
command that changes a value by a step, `MFDK_EFFECT_STEP`. Of two late
`set` commands on one key the first is dropped; late steps
do not drop each other, but a later `set` on an overlapping key drops
them too ([effect](declarations.md#attributes)).

`mfdk_secret` copies a key of a declared secret, as the runtime last
read it, into the caller's buffer and sets the length; a buffer too
short for it gets `MFDK_ERR_SHORT`, the length and no bytes. It locks
and copies, so `process` must not call it, and it logs nothing. As no
call declares a secret, it returns `MFDK_MISSING` in a function declared
from C.

## Image

Only the example is packaged. The target `smoke-c` of `images/Dockerfile`
puts the timecode generator of `tests/c` on the runtime image with the
lock of `examples/timecode`, which fits because the two descriptors are
the same bytes.

A C function with a descriptor of its own needs a
[lock](../concepts/runtime.md#start-checks) of its own: without it the
start and the [self-check](images.md#self-check) exit 78. `mfdk new`,
`mfdk bless` and `mfdk check` take a Rust function only, so for a C
function `jq` writes the lock from the descriptor. The image holds it at
`/opt/mfdk/share/mfdk/lock.json`.

```sh
ext='{}'
./myfn --mfdk-describe > mfdk.descriptor.json
jq -cjS --argjson ext "$ext" \
  --arg sha "$(sha256sum < mfdk.descriptor.json | cut -c1-64)" '
  .components[0] as $c
  | {format: "mfdk-lock/v1", descriptor: "sha256:\($sha)",
     commands: ($c.commands | map_values(.digest)),
     key: ({computeVersion: .function.computeVersion,
            derivationVersion: $c.state.version,
            stateMaxBytes: $c.state.maxBytes,
            depths: ($c.domains | map_values(.depth)),
            extensions: [.extensions[] | select(.contentAffecting) | .name],
            backends: [$c.devices[]?.backend]}
           + ($c.state | with_entries(select(.key == "signalMaxBytes"))))}
  + if $ext == {} then {} else {extensions: $ext} end
' mfdk.descriptor.json > mfdk.lock.json
```

`ext` names every extension that declares a version, as
`{"<name>": {"version": "<version>", "digest": null}}`: the descriptor
does not hold the version. The start compares the lock's bytes, so keep
it as `jq` writes it: keys sorted, no white space, no newline at the end.

With `rt.mode` `capabilities`, the self-check also exits 78 until
`setcap cap_ipc_lock,cap_sys_nice=p` ran on the binary, last in a build stage
as in the scaffold's
[`Dockerfile`](../../crates/mfdk-cli/templates/rust/Dockerfile).

## Compatibility

- `MFDK_ABI_MAJOR` is the library's SONAME suffix. `mfdk_runtime_create`
  refuses another major, a minor newer than the library's, and one
  older than `MFDK_ABI_MINOR_MIN`, the last minor that changed a struct
  in place: such a function is rebuilt against this `mfdk.h`.
  `mfdk_harness_new` does the same; `mfdk_describe_json` is given no
  version and checks none.
- Every struct starts with `struct_size`. From
  `MFDK_ABI_MINOR_MIN` on the header grows only by adding members at the end of a struct and by adding functions; the
  library reads the members `struct_size` covers and takes the rest as
  zero. A member added later starts at or after the struct's size in
  the release before it, so it never lies in an older caller's tail
  padding.
- CI checks the bindings of the header against those of the main a
  change is built on: constants, types and
  functions keep their definitions, and members their types and offsets,
  except a struct the check names with the minor that changes it.
  It also checks that the SONAME is `libmfdk.so.<MFDK_ABI_MAJOR>` and
  that every function of the header is defined with the header's type.
- `MFDK_NONBLOCKING` marks `process` and the tick calls, not
  `process_pull`. clang 20 and later with `-Wfunction-effects` refuse a
  `process` that calls a function without it, such as `malloc`.

## Floating point

A C function's compute code is built with `-ffp-contract=off` and
`-fno-fast-math`, which `mfdk::mfdk`, `mfdk::libm`, `mfdk::harness` and
their pkg-config modules all carry, and `mfdk.h` stops the build with
fast math on. It links `libmfdk_libm.a` (crate `mfdk-libm`) ahead of the
system libm. The archive defines `sin`, `pow` and the other
transcendental functions listed in `crates/mfdk-libm/functions.txt` by
calling the `libm` crate, version 0.2.16 (MIT licence, installed as
`share/doc/mfdk/libm-LICENSE.txt`), with `force-soft-floats`, so they
compute the same bits on every arch and the same as a Rust function. The
compute code is built with `-fno-builtin-<f>` for each of them, so the
compiler does not replace a call; `sqrt`, `fabs` and the other exact
functions stay inline. `bom/bom.yaml` pins the crate under
`contentPins`, and CI checks that `Cargo.lock` holds that version and
checksum.

`mfdk-libm-check <binary>` reads the binary and each shared library it
loads at start, except the C library's and `libmfdk.so`, and fails when
one of them:

| Refused | Because |
|---|---|
| imports a function of `libm.so.6` that is not exact | its code is picked by the CPU |
| imports a vector function (`_ZGV*`) or loads `libmvec.so.1` | the same |
| defines a function of the archive with another size, or as an IFUNC | it is not the archive's, such as glibc's static `libm.a` |
| is a shared library exporting a function of the archive | its own calls can bind to another definition |

A shared library holding the archive passes with
`-Wl,--exclude-libs,libmfdk_libm.a`, which keeps it local. The check
reads symbol tables, so it does not see the definitions of a stripped
binary, nor a library opened later with `dlopen`. The CMake function
`mfdk_check_libm(<target>)` runs it after each build of the target.

## Harness

`libmfdk_harness.a` (crate `mfdk-c-harness`) runs a C function offline,
as `mfdk::test::Harness` runs a Rust one: the parameters as JSON,
commands at chosen indices, inputs fed with `index-stamp@1`, and the
outcome and output bytes of each tick. The archive holds the C ABI and
the pinned libm too, so a test links it alone. `mfdk_harness.h` declares
it. `mfdk_harness_new` takes the ABI major and minor and refuses them as
`mfdk_runtime_create` does. The harness calls no extension hook, so what
a hook sets up is missing.

## Building and linking

```sh
cargo build --release -p mfdk-c -p mfdk-libm -p mfdk-c-harness
crates/mfdk-c/install.sh target/release target/mfdk-prefix
```

`install.sh` takes cargo's release output directory as its first
argument, `target/release` unless `CARGO_TARGET_DIR` is set, and
installs into the directory its second argument names, here
`target/mfdk-prefix`, which git ignores.

| Installed | pkg-config | CMake target |
|---|---|---|
| `lib/libmfdk.so.0`, `include/mfdk.h` | `mfdk` | `mfdk::mfdk` |
| `lib/libmfdk_libm.a` | `mfdk-libm` | `mfdk::libm` |
| `lib/libmfdk_harness.a`, `include/mfdk_harness.h` | `mfdk-harness` | `mfdk::harness` |
| `bin/mfdk-libm-check` | | `MFDK_LIBM_CHECK`, `mfdk_check_libm()` |

A CMake project finds them with `find_package(mfdk 0 CONFIG REQUIRED)`
and `CMAKE_PREFIX_PATH` set to the prefix.

The `mfdk-libm` and `mfdk-harness` modules and targets carry the
compute flags above. `src/bindings.rs` is `mfdk.h` as bindgen reads it;
`bindings.sh` regenerates it, CI checks that it matches, and the library
does not compile if a function it exports differs from the header's.

`tests/c` is a CMake project of C tests over an installed prefix:

```sh
cmake -S crates/mfdk-c/tests/c -B target/c-build -DCMAKE_PREFIX_PATH="$PWD/target/mfdk-prefix"
cmake --build target/c-build && ctest --test-dir target/c-build
```

ctest runs 20 tests and all pass. They need cmake 3.25 or later,
pkg-config and a C compiler.

With `-DMFDK_C_GOLDEN=ON` they also run the timecode generator built for
hard-rt through golden mode on each scenario of `examples/timecode`, and
check that each row it writes is one of the Rust function's. Golden mode
needs a release build and libmxl at `/opt/mxl/lib/libmxl.so.1`, which
the builder of [Start a function](../guides/install.md#5-start-a-function)
holds, with cmake and pkg-config:

```sh
docker run --rm -v "$PWD:/src:ro" -w /src -e CARGO_TARGET_DIR=/tmp/target mfdk-builder:host sh -euc '
  cargo build --locked --release -p mfdk-c -p mfdk-libm -p mfdk-c-harness
  crates/mfdk-c/install.sh /tmp/target/release /tmp/prefix
  cmake -S crates/mfdk-c/tests/c -B /tmp/c-build -DMFDK_C_GOLDEN=ON -DCMAKE_PREFIX_PATH=/tmp/prefix
  cmake --build /tmp/c-build && ctest --test-dir /tmp/c-build'
```

ctest runs 22 tests, the 20 above and the golden cases, and all pass.
