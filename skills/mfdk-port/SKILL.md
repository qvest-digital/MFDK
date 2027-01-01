---
name: mfdk-port
description: Move an existing media function to the MFDK, whatever it is written in - C, C++, Go, Python, a GStreamer or FFmpeg pipeline, another Rust framework. Starts with a written audit of the old function that the user settles, then ports it and proves what was to stay equal. Use when asked to port, migrate, convert, rewrite, modernise or audit a self-written video, audio or data processing function, plugin or pipeline, such as 'port this C++ media function', also when no target and no framework is named, and when asked whether the MFDK can carry one.
---

# mfdk-port

```
audit -> the user settles it -> record the old function -> scaffold
      -> move -> prove -> cut over
```

The audit decides everything after it. Scaffold nothing and write no code
for the port before the user has settled it. An answer that the MFDK does not
fit this function is a good result.

The facts are in the guide
[Port a function](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md):
what maps to what, how to record, compare and cut over. Read it before the
audit, with the
[known limits](https://github.com/qvest-digital/MFDK/blob/main/docs/concepts/limits.md)
and the [declarations](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/declarations.md).
Where pages cannot be fetched, clone `https://github.com/qvest-digital/MFDK`
outside the function and read them there. Links show `main`: read the page at
the MFDK in use, its release tag in place of `main`. A page that is
not there yet, read at `main`.

## 1. Audit

Copy [references/audit.md](references/audit.md) to a file the user can open,
outside the old function's checkout, and fill it in. Work through every
section; it defines the origins, the evidence and the marks, and says what to
look for.

- Read all of the source, not a sample. What was not read, not run or not
  reachable, such as an issue tracker or a shallow history, goes into the
  coverage table, never unsaid.
- Change nothing in the old function, its repository or its tracker. Build
  and run it on this machine only; anywhere else needs the user's OK. So does
  a run here that connects to a running system, as one with the old
  configuration can: read what it connects to first.
- Settle the new function's name with the audit: the old one's, unless the
  user wants another. Its repository, binary and image can differ; name each.
  The MFDK refuses a name that starts with `mxl-`, `mfdk-` or `otlp-`, or is
  one of its own, such as `input` or `clock`. The user then picks another.
- Write down no secret value, only where it is read from.
- Settle each behaviour's origin before its mark, by the template's
  definitions. Never turn "probably" into deliberate: a guess there ports a
  mistake, and one the other way loses something people rely on.

## 2. Settle it with the user

Give the user the path of the audit and, in the message itself, whether to
port at all, what the MFDK cannot carry, and the open decisions: each `ask`,
and each `change` or `drop` that someone can notice. For each, one line on
what happens today, the evidence, the choices and the one you advise.

Write every answer into the audit with its date; it is evidence from then on.
Commit the settled audit to the new function's repository only with the user's
OK, and without what may not be read there.
Go on only when no `ask` is left and each noticeable change is agreed. Without
an answer stop here: the audit is the result. Something found later that the
audit lacks comes back to this step.

## 3. Record the old function

[Record](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#3-record-the-old-function)
its inputs, commands and outputs before anything replaces it, enough to check
every `keep`. A source that follows the clock is recorded by index, without
running it. Where the start of the old function could touch a shared system,
[take its computation out](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#a-start-that-could-touch-a-shared-system)
and note in the audit what that leaves unproven. Recording from a running system needs the user's OK, and so
does committing a recording. Name in the
audit which recording or test proves which item.

## 4. Scaffold and move

Run `mfdk new` as the `mfdk-new` skill says, in the place the user chose
([either is possible](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#4-scaffold)).
That skill also says when to start with `--template source`.
The scaffold brings the skills `mfdk-develop`, which says where each part
goes, and `mfdk-check`: read both from `.agents/skills/` in it and follow
them. Port from the audit, not line by line: `keep` as it is, `change` as
agreed, `drop` not at all.

## 5. Prove it

[Compare](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#6-prove-it-equal)
with the recordings, a test for each `keep` item that names the item's id.
Compare through `process` with the harness, not `compute` alone.
Test each agreed `change` for its new behaviour.

- A difference on a `keep` item is a fault in the port. Never adjust a
  recording, a test or a tolerance to make it pass; a tolerance is the user's
  decision. An agreed difference inside a recording is applied in the test, as
  the guide says.
- A difference no item covers goes back to step 2.
- Golden rows take generated inputs and say nothing about the old function.
  Bless them after the comparison passes.

Finish with `mfdk check`, as `mfdk-check` says.

## 6. Cut over

Build the image and the chart as `mfdk-develop` says,
[try the image on this machine](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/local.md),
then follow the guide's
[cut-over](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#7-cut-over).
Each step that touches a running system needs the user's OK. Never let the
old and the new function write one flow id.

Report from the audit: each `keep` with the test that proves it, or that none
does; each deliberate difference; what was dropped; what stays open.
