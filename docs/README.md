# MFDK documentation

Every page, grouped by what a function's author does, in the order to
read them, with the runtime's internals last. Concept pages explain how
a part works; reference pages list what it holds.

## Start here

- [Overview](../README.md): what MFDK is and what works today.
- [Install](guides/install.md): the source, the `mfdk` command line and
  the domain runtime, and running what needs libmxl.
- [Examples](../examples/README.md): the functions and the commands that
  build and test them.
- [Your first function](guides/first-function.md): the function `mfdk
  new` writes, through a change, its tests and its golden rows.
- [Run a function on this machine](guides/local.md): a function's image in
  Docker, on an MXL domain without a cluster, its input fed and its output
  read.
- [Port a function](guides/port.md): an existing function, in any
  language, to the MFDK, from its audit to the cut-over.
- [Upgrade the MFDK](guides/upgrade.md) (optional for an older pin): a function from the MFDK
  commit it pins to a newer one, its descriptor, lock, golden rows,
  checks and image.
- [`mfdk new`](reference/new.md): the scaffold of a function, its
  refusals, the MFDK it pins, the files it writes and a badge for the
  function's README.
- [Skills and `mfdk skills sync`](reference/skills.md): the five skills
  the MFDK ships, where a sync writes them, its manifest and what it
  refuses.

## Declare a function

- [Add an input](guides/first-function.md#add-an-input): declare it, read
  it in `process`, and feed it in the tests.
- [Declarations](reference/declarations.md): the derives that declare
  parameters, commands and state, and their attributes.
- [Descriptor](reference/descriptor.md): the canonical JSON a function's
  declarations produce, its type vocabulary and the lock beside it.
- [MXL I/O](concepts/mxl-io.md): how a tick reads inputs and writes
  outputs by index, input state and fills, and member flows; an author
  needs its [Reading by index](concepts/mxl-io.md#reading-by-index) and
  [Input state and source](concepts/mxl-io.md#input-state-and-source).
- [Extensions and devices](concepts/extensions.md): hooks around the
  function's start and stop, and devices.
- [Telemetry topics](concepts/telemetry.md): values `process` publishes
  each tick, such as meters, and how the view stream sends them.
- [Change classes](concepts/change-classes.md): what a change of each
  parameter class does to a running set.

## Test it

- [Golden rows and `mfdk bless`](concepts/goldens.md): the offline
  harness, scenarios, golden rows per target triple, and the bless flow.
- [`mfdk check`](reference/check.md): a function's checks in one run,
  the steps and their ids, the results and the report, the exit codes,
  and the merge of the CI cells' reports.
- [Kind runner](reference/kind.md): the scratch kind cluster of a
  checkout, release readiness, the kind cases and
  their report.

## Run it

- [The runtime process](concepts/runtime.md): `mfdk::run` and
  `mfdk::run_pull`, the start checks, readiness, SIGTERM and the exit
  codes; an author needs its
  [Start checks](concepts/runtime.md#start-checks) and
  [Exit codes](concepts/runtime.md#exit-codes).
- [Time](reference/time.md): index and time math from libmxl and the TAI
  clock check.

## Write it in C

- [C ABI](reference/c-abi.md): `mfdk.h` and `libmfdk.so`, declaring and
  running a C function, the C harness, building and linking.

## Deploy and operate it

- Something is wrong: an
  [output or a command](reference/observability.md#logs), an
  [unready or restarting pod](concepts/runtime.md#an-unready-pod), a
  [lost node](concepts/runtime.md#a-lost-node), a
  [refused or stuck upgrade, or one to call
  off](reference/chart.md#after-a-refused-or-stuck-upgrade).
- [Revoke a key](reference/chart.md#revoke-a-key): a session key, an API
  token or the issuer's key.
- [Build an image](guides/build.md): a function's container image, and
  its self-check.
- [Deploy](guides/deploy.md): a function on a local kind cluster with
  Helm.
- [Customize](guides/customize.md): parameters, mode and replicas, and
  the image base.
- [Chart](reference/chart.md): the Helm chart generated from a
  descriptor, the `mfdk-chart` library and the objects of each mode.
- [Function release](reference/release.md): the reusable workflow that
  builds a function's images, merges their index and pushes its chart.
- [Images](reference/images.md): the runtime, witness and builder images,
  the self-check, the image smoke and what a release publishes.
- [Observability](reference/observability.md): probes, status pages,
  metrics, the JSON log, dashboards and alert rules.
- [NMOS IS-04, IS-05 and IS-12](concepts/nmos.md): the resources an
  instance serves on the Node API, their ids and versions, registration
  with a registry, connections through the IS-05 Connection API, and the
  IS-12 device model.
- [Known limits](concepts/limits.md): which updates keep the output, and
  what can stop it, split it or lose a command;
  [how far away a witness may be](concepts/witness.md#how-far-away-it-may-be).
- [Command HTTP API](reference/http-api.md): the routes, the checks
  before the log, the problem registry, the OpenAPI document and the
  view stream.

## Internals

How the runtime does what the pages above describe.

### Scheduling

- [Scheduler](concepts/scheduler.md): a tick's instants, the params feed,
  the hard-rt and pull hosts, and the tick threads' priorities.
- [RT set-up](concepts/rt-setup.md): the CPU baseline, the process and
  thread set-up, the denormal mode, and the no-allocation and lint gates.
- [Domain runtime and BOM](reference/domain-runtime.md): libmxl built per
  arch from a pinned revision, and the `mxl-sys` bindings.

### Commands

- [Commands in the log](concepts/commands.md): a command from receipt to
  its apply point, admission, dedup and timing.
- [The live reducer](concepts/reducer.md): applying committed commands to
  the live state and feeding the params each tick reads.

### Replicas

- [Replication](concepts/replication.md): the log, its store and the
  channels between voters.
- [Contact and the fence](concepts/contact.md): the contact reports, the
  fence on committing a tick, and the quorum gate.
- [Commit and withhold](concepts/commit-and-withhold.md): how each
  replica commits, holds or withholds a tick, and the leader's decisions.
- [Verification and observations](concepts/verification.md): clock steps,
  unit hashes and verdicts, and the timing values the leader observes.
- [Joins, snapshots and restarts](concepts/joins.md): how a replica joins
  a running set, the snapshot format, and restarts.
- [Departures](concepts/departures.md): leaving a set from SIGTERM, the
  departure gate and the hand-over.
- [The witness](concepts/witness.md): the third voter of a 2 + W set and
  the `mfdk-witness` binary.
- [Common-mode faults](concepts/faults.md): faults in `reduce`, `derive`
  and `process`, the fault record and the halt rule.
