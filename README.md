# MFDK

The Media Function Development Kit (MFDK) is a Rust library with a C
application binary interface (ABI) for writing media functions.
These programs produce, read, analyse or process media streams as
[Media eXchange Layer (MXL)](https://github.com/dmf-mxl/mxl) flows, media in shared memory in
which every grain or sample has an index. In progressive video a grain
is one frame. Interlaced video runs at the field rate. Audio counts
samples. See [MXL I/O](docs/concepts/mxl-io.md).

A function declares its inputs, outputs, parameters and commands.
Its code processes one tick, a block of indices. MFDK runs that code at the flow's rate, reads
and writes the flows, applies each command at a set tick, and runs the
function as one process or as a set of replicas that write the same
output.

## Status

[Releases](https://github.com/qvest-digital/MFDK/releases) are candidates
for 0.1.0. Each publishes signed [images and the library
chart](docs/reference/images.md#release) for amd64 and arm64; a function
takes the crates by git at the release's commit. Below 1.0.0 the API, the
C ABI and the file formats can change between releases, and the release
notes mark each breaking change.
[Known limits](docs/concepts/limits.md) says which updates keep the output
of a running set and which faults interrupt it.

## What it needs

Building needs Linux on amd64 or arm64, Rust and Docker:
[Install](docs/guides/install.md) names the versions. A function reads and
writes flows of an MXL domain on its own node, and its chart runs it on
Kubernetes. The replicas of a set write one flow each, which
[mxl-k8s](https://github.com/qvest-digital/mxl-k8s) merges into the output:
a set needs its CRD to install, and for that output its controller with
[mxlfs on](docs/reference/chart.md#merged-outputs).

## Where to start

1. [Install](docs/guides/install.md): get a release and create `demo`.
2. Read [Terms](#terms), then optionally run the [examples](examples/README.md) in `MFDK/`.
3. [Your first function](docs/guides/first-function.md): change the
   counter in `functions/demo/` and test it.
4. Explore the [documentation](docs/README.md).
5. For contributors only: [AGENTS.md](AGENTS.md), the rules for changing
   this repository.

After installation the directories look like this.

```text
parent/
  MFDK/             source and examples
  functions/demo/   new function
```

If the [HTTPS clone](docs/guides/install.md#1-get-the-source) invokes SSH,
check Git's `insteadOf` rules. Ignoring global configuration also hides
any commit identity set there. Check the identity again before scaffolding.

## Terms

- **Flow, grain, sample:** one stream of indexed units. A video index
  identifies a frame or field, a data index a grain and an audio index
  a sample ([MXL I/O](docs/concepts/mxl-io.md)).
- **Clock domain, tick:** the clock a function's ports run on, with a
  rate, and one step of it; a 48 kHz audio input on a 50/1 domain reads
  960 samples a tick.
- **Real time (RT):** on a hard-rt domain the runtime owns the tick thread.
  On a soft-rt pull domain the function's own loop asks for each tick.
- **Instance:** one deployment of a function, with its values: parameters,
  mode, and the flows its ports read and write.
- **Descriptor:** the function's declaration as canonical JSON, which
  its binary prints with `--mfdk-describe`.
- **Engine, replica, witness:** an engine is one process of an instance
  that computes the ticks; the replicas of a set are its engines and, at
  2 + W, the witness, a third voter that stores the log and votes but
  runs no function code.
- **Golden rows:** what a function computes for one scenario, as a hash
  per output and of the state after each command, recorded per target
  triple: [Golden rows](docs/concepts/goldens.md).
- **L2, L3:** an output's identity across the replicas of a set: L3
  outputs are equal bit for bit and hashed per unit, L2 outputs compute
  alike but not bit for bit and are not hashed:
  [Unit hashes](docs/concepts/verification.md#unit-hashes).
- **class-1, class-3:** a `stateless` component, which a joining
  replica starts on from a snapshot (a copy of the replicated state), and an `unbounded` one, which
  carries content from tick to tick in its signal state that a joiner
  takes from a donor (another engine):
  [Join classes](docs/concepts/joins.md#join-classes).

## What it gives a function

- **Declarations.** Parameters, commands and state are Rust types with
  derives; one `describe` call declares clock domains, inputs, outputs and
  modes. The binary prints the result, its descriptor:
  [Declarations](docs/reference/declarations.md),
  [Descriptor](docs/reference/descriptor.md).
- **A process to run in.** `mfdk::run` gives the function a real-time tick
  thread; `mfdk::run_pull` hands each tick to the function's own loop.
  Start checks, readiness, SIGTERM and exit codes:
  [The runtime process](docs/concepts/runtime.md).
- **MXL I/O by index.** Each tick reads its inputs and writes its outputs
  at the tick's own indices: [MXL I/O](docs/concepts/mxl-io.md).
- **Replication.** A function runs in one of three
  [modes](docs/reference/chart.md#modes): a singleton, one process;
  lockstep N, N engines that each compute every tick; or 2 + W, two
  engines and a [witness](docs/concepts/witness.md), a voter that runs no
  function code. A replicated log carries the commands, so every engine
  applies each one at the same tick:
  [Replication](docs/concepts/replication.md),
  [Commit and withhold](docs/concepts/commit-and-withhold.md).
- **Commands over HTTP**, with an OpenAPI document built from the
  descriptor: [Command HTTP API](docs/reference/http-api.md). The
  [Rust client](docs/reference/http-api.md#rust-client) and
  [browser module](docs/reference/http-api.md#browser-module) resume
  the control stream across replicas. The API takes
  the identities `MFDK_AUTH_MODE` sets up, `oidc`, `token` or `off`;
  unset, otherwise valid REST requests get 401. See [Identity and
  roles](docs/reference/http-api.md#identity-and-roles) for exceptions.
- **Tests of what it computes.** A harness runs the function offline.
  Golden rows pin its output per CPU architecture, and `mfdk bless` writes
  and checks them: [Golden rows](docs/concepts/goldens.md).
- **Skills for coding agents.** `mfdk` ships five skills. `mfdk new`
  commits three to the function. `mfdk skills sync --user` installs the
  ones to start, port and upgrade a function for all of a user's work.
  `mfdk skills sync` updates the function's and
  `mfdk check` refuses versions that differ from the ones shipped with
  the CLI. See [Skills](docs/reference/skills.md).
- **[NMOS IS-04](docs/concepts/nmos.md).** When enabled, every engine
  serves the same resources, including receiver capabilities and port
  groups, on the Node API. One process
  registers them with the configured registry.
- **Observability.** Metrics, JSON logs, health probes, status pages,
  dashboards and alert rules:
  [Observability](docs/reference/observability.md).
- **C.** `mfdk.h` and `libmfdk.so` run a C function on the same core:
  [C ABI](docs/reference/c-abi.md).
- **Deployment parts.** A Helm chart generated from the descriptor, and
  the runtime, witness and builder images:
  [Chart](docs/reference/chart.md), [Images](docs/reference/images.md).

## How it fits together

A function is four calls. `describe` declares it. `reduce` applies a
command to the command state. `derive` turns that state into the
parameters a tick reads. `process` computes one tick. MFDK is everything
below them.

```mermaid
flowchart TB
  fn["a function: describe, reduce, derive, process"]
  c["C ABI: mfdk.h, libmfdk.so"]
  sdk["mfdk: derives, run, run_pull, test harness, golden mode"]
  describe["mfdk-describe: declarations, descriptor"]
  runtime["mfdk-runtime: the process, start checks, signals"]
  rt["mfdk-rt: tick scheduler"]
  replica["mfdk-replica: log, contact, commit"]
  api["mfdk-api: command HTTP API"]
  nmos["mfdk-nmos: NMOS node and connection APIs"]
  obs["mfdk-obs: metrics, logs, probes"]
  io["mfdk-mxl, mfdk-time: flows and time by index"]
  libmxl["libmxl, loaded through mxl-sys"]
  fn --> sdk
  fn -. "or in C" .-> c --> sdk
  sdk --> describe
  sdk --> runtime
  runtime --> rt & replica & api & nmos & obs
  rt --> io --> libmxl
```

## Licence

Apache-2.0, see [LICENSE](LICENSE).
