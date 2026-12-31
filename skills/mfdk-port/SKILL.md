---
name: mfdk-port
description: Move an existing media function to the MFDK, whatever it is written in - C, C++, Go, Python, a GStreamer or FFmpeg pipeline, another Rust framework - and prove it still computes the same. Use when asked to port, migrate, convert, rewrite or move a self-written media function, plugin or pipeline to the MFDK, or whether the MFDK could carry one.
---

# mfdk-port

The result is a new function on the MFDK that gives what the old one
gives. Decide what maps before writing code, and say what does not fit:
a function the MFDK does not cover is a valid answer.

## 1. Take stock of the old function

List each item with the file and line that defines it. Run the old
function where the code leaves a question open.

- Media: how it enters and leaves (MXL flows, network, files, devices),
  formats, frame sizes, channels, rates.
- Timing: what starts a step, its latency, what it does on a late, missing
  or repeated input.
- State: what it keeps from step to step, what it stores and reloads.
- Control: every route, message, argument, default and role.
- What others read: metrics, log lines, NMOS ids, flow ids, a web page.
- Settings, secrets, devices, libraries, their licences.
- Whether the same input gives the same bytes on every run.

## 2. Map it, with the user

Read the [declarations](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/declarations.md)
and the [known limits](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/limits.md).

| old | on the MFDK |
|---|---|
| media in and out | ports on MXL flows: video as v210 or v210a, audio as 32-bit float, ancillary data, events |
| SRT, RTP, ST 2110, files, a capture card | no port for it. Another function brings the media into MXL, or an [extension](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/extensions.md) of your own code opens the device |
| its clock or main loop | one clock domain with a rate and a block; `process` runs once per tick and reads each input at the tick's index |
| inputs of several rates | video and data at the domain's rate, audio at its own; the MFDK converts none, and an input of another rate reads its [fill](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/mxl-io.md#input-state-and-source) |
| settings fixed at start | parameters |
| settings changed on air | commands, applied by `reduce` to the state |
| history such as a delay line or a filter | the function's own fields, declared `unbounded`, with a size limit |
| stored state | nothing reads the old store: the function starts on its declared defaults and takes commands |
| its control API | [fixed routes](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/http-api.md#routes) below `/api/v1`, a command each; no routes of its own |
| its web page | static files the function [serves](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/http-api.md#a-functions-own-ui), calling the new routes |
| its metrics | [declared ones](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/observability.md#a-functions-metrics), named `<function>_<name>`, without labels |
| its NMOS resources | [the MFDK's](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/nmos.md#resources), for the MXL transport, with ids derived from the instance: the old ids are gone |

By what it is written in:

- **Rust:** the computation moves; the framework around it goes.
- **C, C++:** rewrite the computation in Rust, or call it from Rust as a
  library linked into the binary. The
  [C ABI](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/c-abi.md)
  runs a C function as it is, but `mfdk new`, `mfdk bless` and `mfdk check`
  take a Rust function only.
- **Go, Python and others:** the MFDK has no binding for them. Rewrite the
  computation in Rust.
- **GStreamer, FFmpeg:** sources, sinks, queues, clocks and sync go, the
  runtime does that. What each remaining element or filter computes becomes
  code; a codec or a filter library is called as a C library.

A set of engines needs each engine to compute the same. Code that reads a
clock, draws random numbers, races threads or picks instructions by CPU
does not: fix it, or run the function as a singleton. The lints see Rust
only, so check a C library for this by hand.

Give the user the table filled in for this function: kept as it is, changed
and for whom, not covered. Get an answer for each change and each gap
before going on. Never change a contract silently. If what is not covered is
the point of the function, recommend not to port it.

## 3. Record the old function

Before replacing anything, save what the old function reads and writes, as
raw grains or samples with their indices, and the commands with the index
each took effect at. Cover the start, each command, a missing input and the
extremes of the content. Keep it short, and only media the user may commit.

## 4. Scaffold

Ask whether it gets a repository of its own or stays in the old one. Run
`mfdk new` as the `mfdk-new` skill says. For the old repository, scaffold in
a directory outside it and copy the files that `git ls-files` lists there onto
a branch; a file both have is the user's call.

The scaffold brings the skills `mfdk-develop`, for where each part goes, and
`mfdk-check`. Follow them from here on.

## 5. Move it over

1. The computation into `compute/`, as functions of their arguments alone.
   Its `clippy.toml` lists what it may not call.
2. The recordings into `compute/tests/`, read with `include_bytes!`, as
   `compute/` may open no file. One test per recording: feed the inputs,
   compare with the old output.
3. The declarations into `src/lib.rs`: ports, domain, parameters, commands,
   state. `process` hands each tick to `compute`.
4. The scaffold's counter goes. Change `src/main.rs`, `tests/no_alloc.rs` and
   the scenario with it; the rows of a scenario you delete go with
   `mfdk bless --arch host --prune`, never by hand.

Integer output is equal byte for byte. Floating point can differ in the last
bits, as `compute/` takes `sin`, `exp` and the like from the software `libm`:
name the largest difference and let the user accept a bound, never widen one
to pass a test. Any other difference is a fault in the port, or one in the
old function that the user decides to keep or fix.

Then pin the new function with
[golden scenarios](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/goldens.md#scenarios-and-rows).
Their inputs come from the generator `index-stamp@1`, not from a recording:
rows hold later changes to this result, and say nothing about the old
function. Bless and check:

```
MFDK_BLESS=1 cargo test --locked
mfdk bless --arch host
mfdk check
```

## 6. Image, chart and cut-over

Build the image and render the chart as `mfdk-develop` says, and try it on a
[local cluster](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/deploy.md).
The runtime image holds no shell and few libraries: link a C library
statically, or add it to the image. Then, each step with the user's OK:

1. Run the new function beside the old one, on the same inputs, with output
   flow ids of its own. Compare the outputs, the load and the latency.
2. Either point the readers at the new flows, or stop the old function and
   install the new one with the old output ids. Never let both write one flow
   id: the new one then
   [exits](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/mxl-io.md#flows-of-the-process).
   The second way interrupts the output.
3. Move the clients of the API, the NMOS controllers, dashboards and alerts.
4. Keep the old function ready to start until the user drops it. To go back,
   stop the new one first.

Report what was compared and how, every changed contract, and what the port
does not cover.
