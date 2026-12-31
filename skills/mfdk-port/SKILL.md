---
name: mfdk-port
description: Move an existing media function to the MFDK, whatever it is written in - C, C++, Go, Python, a GStreamer or FFmpeg pipeline, another Rust framework. Starts with a written audit of the old function that the user settles, then ports it and proves what was to stay equal. Use when asked to port, migrate, convert, rewrite or move a self-written media function, plugin or pipeline to the MFDK, to audit one for that, or to say whether the MFDK can carry it.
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
outside the function and read them there.

## 1. Audit

Copy [references/audit.md](references/audit.md) to a file the user can open,
outside the old function's checkout, and fill it in. Work through every
section; it says what to look for and what each column takes.

- Read all of the source, not a sample. What was not read, not run or not
  reachable, such as an issue tracker or a shallow history, goes into the
  coverage table, never unsaid.
- Change nothing in the old function, its repository or its tracker. Build
  and run it on this machine only; anywhere else needs the user's OK.
- Write down no secret value, only where it is read from.

For each behaviour settle where it comes from before deciding what becomes
of it:

| origin | needs |
|---|---|
| deliberate | evidence that gives the intent: documentation, a comment, a commit message, an issue, a test written for this behaviour, or the user's word |
| incidental | evidence that nobody chose it: the same sources call it temporary, a workaround or a leftover, or its reason is gone |
| defect | evidence that it is wrong: a report, a failing case, or a contradiction with the documentation or a standard |
| unknown | everything else |

Code shows what happens, not that it was meant. A comment that restates the
code, a test that only pins today's output, a tidy implementation and long
use are no evidence of intent. Sources that disagree make it unknown; cite
both. Never turn "probably" into deliberate: a guess there ports a mistake,
and one the other way loses something people rely on.

Then mark each item:

- **keep**: deliberate, and the MFDK can carry it unchanged.
- **change**: the port behaves differently, by a fix or because the MFDK does
  it another way. Say who notices.
- **drop**: it is not ported. Say who loses it.
- **ask**: the user has to decide. Every unknown that anyone outside the
  process can notice is an ask.

## 2. Settle it with the user

Give the user the path of the audit and, in the message itself, whether to
port at all, what the MFDK cannot carry, and the open decisions: each `ask`,
and each `change` or `drop` that someone can notice. For each, one line on
what happens today, the evidence, the choices and the one you advise.

Write every answer into the audit with its date; it is evidence from then on.
Go on only when no `ask` is left and each noticeable change is agreed. Without
an answer stop here: the audit is the result. Something found later that the
audit lacks comes back to this step.

## 3. Record the old function

[Record](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#3-record-the-old-function)
its inputs, commands and outputs before anything replaces it, enough to check
every `keep`. Name in the audit which recording or test proves which item.

## 4. Scaffold and move

Run `mfdk new` as the `mfdk-new` skill says, in the place the user chose
([either is possible](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#4-scaffold)).
The scaffold brings the skills `mfdk-develop`, which says where each part
goes, and `mfdk-check`: read both from `.agents/skills/` in it and follow
them. Port from the audit, not line by line: `keep` as it is, `change` as
agreed, `drop` not at all.

## 5. Prove it

[Compare](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#6-prove-it-equal)
with the recordings, a test for each `keep` item that names the item's id.
Test each agreed `change` for its new behaviour.

- A difference on a `keep` item is a fault in the port. Never adjust a
  recording, a test or a tolerance to make it pass; a tolerance is the user's
  decision.
- A difference no item covers goes back to step 2.
- Golden rows take generated inputs and say nothing about the old function.
  Bless them after the comparison passes.

Finish with `mfdk check`, as `mfdk-check` says.

## 6. Cut over

Build the image and the chart as `mfdk-develop` says, then follow the guide's
[cut-over](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/port.md#7-cut-over).
Each step that touches a running system needs the user's OK. Never let the
old and the new function write one flow id.

Report from the audit: each `keep` with the test that proves it, or that none
does; each deliberate difference; what was dropped; what stays open.
