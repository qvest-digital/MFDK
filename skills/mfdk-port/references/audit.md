# Audit of <function>

<!-- The template of a port's audit. Copy it, fill in every section, and
delete these comments and "How to fill it in". An empty section says "none
found" and where that was looked for. -->

## How to fill it in

One row under [Items](#items) per behaviour that someone could rely on or be
hurt by; a default, a limit and an error path are behaviours too. Settle its
origin first, then its mark.

### Origin

| origin | needs |
|---|---|
| deliberate | evidence that gives the intent: documentation, a comment, a commit message, an issue, a test written for this behaviour, or the user's word |
| incidental | evidence that nobody chose it: the same sources call it temporary, a workaround or a leftover, or it quotes the reason and shows that it is gone |
| defect | evidence that it is wrong: a report, a failing case, or a contradiction with a standard |
| unknown | everything else |

Evidence quotes the words that give the intent and names their source: a
document, `path:line`, a commit, an issue, or who said it and when. A bare
`path:line` shows that the behaviour exists, not why, and leaves it unknown.
For a failing case it is the command and its result.

Code shows what happens, not that it was meant. A comment that restates the
code, a test that only pins today's output, a tidy implementation and long
use are no evidence of intent. Where two sources of intent disagree, such as
the documentation and a commit message, the origin is unknown and both are
quoted. Code that
contradicts its only source of intent is unknown too, unless a report, a
failing case or a standard shows that the code is wrong.

### Mark

| mark | when |
|---|---|
| keep | it is deliberate, or the user decided to keep it, and the MFDK can carry it unchanged |
| change | the port behaves differently, by a fix or because the MFDK does it another way; say who notices |
| drop | it is not ported; say who loses it |
| ask | the user has to decide: every unknown that anyone outside the process can notice, and any other item in doubt |

An unknown that nobody outside the process can notice is changed or dropped
without asking; its row says "not noticeable, because ...".

An answered `ask` gets the mark the user chose, and its row quotes the answer.
Where the answer says why the behaviour is there, that is evidence and sets the
origin; where it only decides what to do, the origin stays unknown.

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

<!-- on the MFDK  the declaration, command, route or page that carries it, or
             "nothing maps"
proof        for keep: the recording or test, filled in as the port goes -->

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
sizes, when a grain is written against its own time, ahead, at or after it,
latency from input to output and what it consists of, buffers, how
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
instances, how it is updated and what an update interrupts. What the MFDK
asks for instead belongs to the open decisions. CPU: with hard-rt
capabilities whole cores, 2 per hard-rt domain (1 without SMT) and 2 more;
without them 1, or what the chart value `resources.cpu` says. MXL history: a tick period of
33 ms or more needs above libmxl's default 200 ms for a reader's full
margin. -->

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
documentation, tests, a run, people. What was looked at names the files read,
the commit range, the query or the command with its result; "yes" does not
count. "not looked at" with the reason is a valid row, a missing one is not. -->

| source | what was looked at, and how | what is left out, and why |
|---|---|---|

## Deliberate differences

<!-- Filled in as the port goes: each agreed change and drop as built, by item
id. A difference not listed here is a fault. -->

| item | old | new | agreed |
|---|---|---|---|
