# Audit of <function>

<!-- The template of a port's audit. Copy it, fill in every section and
delete these comments. An empty section says "none found" and where that was
looked for. `path:line`, a commit or an issue names each source. -->

| | |
|---|---|
| source | repository, commit, date of the audit |
| what it does | two or three sentences |
| who uses it | the functions, people and systems that read, control or watch it |
| advice | port it, port it in part, or do not port it, and why |

## Open decisions

<!-- Filled in last, read first. Every `ask`, and every `change` or `drop`
someone can notice. The answer names who gave it and when. -->

| item | today | choices, the advised one first | answer |
|---|---|---|---|

## Items

<!-- One row per behaviour that someone could rely on or be hurt by, from all
sections below; a default, a limit and an error path are behaviours too.

origin    deliberate, incidental, defect or unknown
evidence  the source that gives the intent; empty makes the origin unknown
on the MFDK  the declaration, command, route or page that carries it, or
          "nothing maps"
mark      keep, change, drop or ask
proof     for keep: the recording or test, filled in as the port goes -->

| id | behaviour today, with its source | origin | evidence | on the MFDK | mark | proof |
|---|---|---|---|---|---|---|
| F1 | | | | | | |

## Survey

<!-- What was found, in prose or lists. Each behaviour also gets a row above:
F features, T timing, S state, I interfaces, D dependencies and deployment. -->

### Features

<!-- What it does for its users, each mode and option. Options nobody sets,
code nothing calls, features the documentation names and the code lacks, and
the other way round. The arithmetic of the content: ranges, rounding,
clipping, colour and channel order, dither, what happens at the edges. -->

### Architecture and data flow

<!-- A diagram from input to output: processes, threads, queues with their
sizes, copies, format conversions, and where control enters. Which part
computes content and which only moves it. -->

### Timing

<!-- What starts a step: a clock, an input, a timer, a loop. Rates and block
sizes, latency from input to output and what it consists of, buffers, how
inputs are aligned with each other. What happens on a late, missing, repeated
or out-of-order input, on overload, and at a clock step. Measured load. -->

### State

<!-- What is kept from step to step and how far it reaches back, what is
stored, where and in which format, what a restart restores and what it loses,
what several instances share. -->

### Interfaces

<!-- Media: every input and output with transport, format, geometry, channels,
rate, how it is addressed and what it does when absent.
Control: every route, message, topic and argument with default, range, error,
order of effect, and who may call it.
Observed: metrics, logs others parse, health probes, web pages, NMOS
resources and ids.
Settings: environment, files, flags, secrets by name, with defaults. -->

### Dependencies

<!-- Libraries with version and licence, codecs, devices, drivers, services
it calls. For each: threads of its own, code picked by CPU, results that vary
from run to run, whether both architectures have it. -->

### Deployment

<!-- Image, chart or unit files, resources, privileges, placement, number of
instances, how it is updated and what an update interrupts. -->

### Tests

<!-- What is tested and what each test asserts: an intended behaviour, or
today's output. Run them and give the result. What has no test. Whether the
same input gives the same bytes twice, tried rather than assumed. -->

### Known defects

<!-- Open and closed issues, TODO, FIXME, HACK and XXX, disabled tests,
reverted commits, special cases for one user or device, retries and sleeps,
workarounds for a dependency and whether that is fixed by now. Look in the
tracker, `git log`, `git blame` of odd lines, the changelog. -->

## Coverage

<!-- One row per source of knowledge: each source directory, history, tracker,
documentation, tests, a run, people. "no" is a valid answer, a missing row
is not. -->

| source | looked at | what is left out, and why |
|---|---|---|

## Deliberate differences

<!-- Filled in as the port goes: each agreed change and drop as built, by item
id. A difference not listed here is a fault. -->

| item | old | new | agreed |
|---|---|---|---|
