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
    rt -->|process| tick["C process: mfdk_tick_* calls"]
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

`mfdk_describe_json` returns the descriptor's canonical bytes, or the
reason a declaration is refused. `tests/c/tcgen.c` declares the
timecode generator of `examples/timecode` in C, and its descriptor
equals the committed one byte for byte. Run through C `reduce`, `derive`
and `process` in the offline harness, it computes the Rust generator's
golden rows.

## Running

`mfdk_runtime_create` checks the ABI version, declares the function and
blocks SIGTERM, SIGINT and SIGHUP. It also ignores SIGPIPE while its
action is the default, as a Rust program's start-up does, so a write to a
peer that has closed fails instead of ending the process; an action the
program set stays. An ignored SIGPIPE stays ignored across exec: children
a C function starts with fork and exec, `posix_spawn` or `system` inherit
it, unlike those of Rust's `Command`. `mfdk_runtime_run` runs the runtime
with the process's command line and returns its exit code, so
`--mfdk-describe` prints the descriptor as for a Rust function.
`mfdk_runtime_request_stop` sends the process SIGTERM, which the runtime
takes as its stop. One runtime exists per process.

`mfdk_runtime_run` runs a hard-rt domain and refuses another before
anything runs, unless it prints the descriptor or runs golden mode,
which it does for every class. `mfdk_runtime_create` refuses a control
domain, which no runtime call runs. Each reason is logged as
`c_abi.refused`.

`process` reads inputs with `mfdk_tick_input` and writes outputs with
`mfdk_tick_output`, for video and data ports. The ABI has no calls for
audio or event ports, for a pull host's tick loop, or for command UI
hints, devices and extensions in a declaration.

## Compatibility

- `MFDK_ABI_MAJOR` is the library's SONAME suffix. `mfdk_runtime_create`
  refuses another major, or a minor newer than the library's.
- Every struct starts with `struct_size`. The header grows only by
  adding members at the end of a struct and by adding functions; the
  library reads the members `struct_size` covers and takes the rest as
  zero. A member added later starts at or after the struct's size in
  the release before it, so it never lies in an older caller's tail
  padding.
- CI checks the bindings of the header against main's, until a release
  exists: constants, types and functions keep their definitions, and
  members their types and offsets. It also checks that the SONAME is
  `libmfdk.so.<MFDK_ABI_MAJOR>` and that every function of the header
  is defined with the header's type.
- `MFDK_NONBLOCKING` marks `process` and the tick calls. clang 20 and
  later with `-Wfunction-effects` refuse a `process` that calls a
  function without it, such as `malloc`.

## Building and linking

```sh
cargo build --release -p mfdk-c
crates/mfdk-c/install.sh target/release/libmfdk_c.so <prefix>
```

The prefix then holds `lib/libmfdk.so.0`, `include/mfdk.h`, the
pkg-config module `mfdk` and the CMake package `mfdk` with the target
`mfdk::mfdk`. `src/bindings.rs` is `mfdk.h` as bindgen reads it;
`bindings.sh` regenerates it, CI checks that it matches, and the library
does not compile if a function it exports differs from the header's.

`tests/c` is a CMake project of C tests over an installed prefix:

```sh
cmake -S crates/mfdk-c/tests/c -B build -DCMAKE_PREFIX_PATH=<prefix>
cmake --build build && ctest --test-dir build
```
