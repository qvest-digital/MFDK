# MFDK documentation

The documentation of the MFDK is indexed here, one entry per document.

- [Descriptor](reference/descriptor.md): canonical JSON, the type
  vocabulary, the canonical encoding of values, the descriptor `describe`
  produces and its lock.
- [Domain runtime and BOM](reference/domain-runtime.md): libmxl built per
  arch from the pinned revision, its key, and the `mxl-sys` bindings that
  load it.
- [Images](reference/images.md): the runtime and witness images, how
  they are assembled, the accelerator flavour, the builder, the
  self-check and the image smoke.
- [Replication](concepts/replication.md): the log's store, the channels
  between voters, and the openraft behaviours the log relies on.
- [Time](reference/time.md): index and time math from libmxl, its
  offline copy for the test harness, and the TAI clock check.
- [Declarations](reference/declarations.md): the derives that declare a
  function's parameters, commands and state, and their attributes.
- [Change classes](concepts/change-classes.md): what a change of each
  parameter class does to a running replica set, and the rules and the
  sweep that hold a declared class to it.
- [Contact and the fence](concepts/contact.md): the contact reports
  between voters, the fence on committing a tick, the apply deadline and
  the quorum gate.
- [Chart](reference/chart.md): the function chart generated from a
  descriptor, the `mfdk-chart` library it includes, the objects of each
  mode and the class readiness expression.
- [Kind runner](reference/kind.md): the scratch kind cluster of a
  checkout, the function releases and their handle, the kind cases and
  their report.
- [Commands in the log](concepts/commands.md): the envelope, stamping
  and the apply lead, admission and dedup, enabling commands, and the
  timeline.
- [Command HTTP API](reference/http-api.md): the routes, a command
  request and its activation, the checks before the log, the problem
  registry and the OpenAPI document built from the descriptor.
- [The live reducer](concepts/reducer.md): the thread that applies
  committed commands to an engine's live state at their apply deadline,
  in apply order, and pushes the params each tick reads; restore from a
  snapshot and the reduced-through bound.
- [MXL I/O](concepts/mxl-io.md): reading inputs by index, input state,
  source and fills, committed flows and `accept`, writing member flows
  with INVALID grains and zero blocks, member flow ids, the process's
  own flows and their take-over, and the event envelope.
- [Commit and withhold](concepts/commit-and-withhold.md): one tick's
  commit, hold or withhold, the evidence for a commit through, the
  rank order, the leader's turn and decisions, and the answers.
- [Observability](reference/observability.md): the ops listener, the
  health probes and the status pages, the metrics and their schema, a
  function's metrics and log records, the JSON log and its events, and
  the dashboards and alert rules.
- [The runtime process](concepts/runtime.md): `mfdk::run` and
  `mfdk::run_pull`, the start checks, readiness, SIGTERM and the exit
  codes.
- [Scheduler](concepts/scheduler.md): a tick's instants, write lateness,
  the params feed, the writer token, the rings, the tick loop of the
  hard-rt and pull hosts, foreign-writer detection, and the tick
  threads' priorities.
- [Verification and observations](concepts/verification.md): the clock
  guard and clock steps, unit hashes and verdicts, resume after a
  withdrawal, the timing values the leader observes, input liveness,
  history and flow, and the margin floor.
- [Joins, snapshots and restarts](concepts/joins.md): a join as a
  learner, the class-3 join by core transfer and replay, the replay
  thread and the hand-off slot, the snapshot's format and config hash,
  the contact core after an install, peer slots and shadow.
- [Common-mode faults](concepts/faults.md): faults in `reduce`,
  `derive` and `process`, the fault record, its signal handler and its
  halt rule, and the leader's verdict.
- [RT set-up, the denormal mode and the RT gates](concepts/rt-setup.md):
  the CPU baseline preflight, the process and thread steps and their
  report, the CPU plan, the denormal mode, the no-allocation gate,
  RealtimeSanitizer and the deny lists MFDK-LNT-001 to 004.
- [`mfdk new`](reference/new.md): the scaffold of a function, its
  refusals, the MFDK it pins and the files it writes.
- [Golden rows and `mfdk bless`](concepts/goldens.md): the offline
  harness, scenarios, golden mode and its perturbation replay, the row
  table, the bless flow with emulation and CI's dry run, and the three
  classes of a difference.
- [Departures](concepts/departures.md): the classes of a departure, the
  steps from SIGTERM to leaving, the `Departure` entry and writing until
  its apply point, the departure gate with `T_gate` and the 2 + W
  bounds, the hand-over by silence, and the leader's remedy for a pod a
  revert left behind.
- [The witness](concepts/witness.md): the third voter of a 2 + W set,
  its metadata-only snapshot, its store bound, log cap and purge rule,
  `log_stranded` and a fresh incarnation, its readiness, and the static
  `mfdk-witness` binary.
- [C ABI](reference/c-abi.md): `mfdk.h` and `libmfdk.so`, declaring a
  function with field tables, devices and extensions, running it, the
  tick calls of each port kind, the signal state, the pull loop, struct
  growth and the ABI check, the pinned libm and its link check, the C
  harness, and building, installing and linking.
- [Extensions and devices](concepts/extensions.md): the hooks and their
  order and deadlines, metric families and the staging hook, devices,
  their backends and a device absent at start.
