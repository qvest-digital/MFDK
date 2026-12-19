---
name: docs-upkeep
description: Keep the MFDK repository's README, docs, guides, examples and skills correct, short and complete as the code changes, and review them. Use when changing code, a CLI verb or flag, a schema, a default, an exit code, a metric or an example in this repository; when writing or revising a README, guide, concept or reference page, an example or a skill; and when reviewing any pull request here.
---

# Docs upkeep

The docs are for a reader who knows nothing else about MFDK. They stay
true to the code on `main`, say each fact once, and stay short.

## Where docs live

| place | holds |
|---|---|
| `README.md` | the entry point: what MFDK is, what works today, where to start |
| `docs/README.md` | the map: every page, grouped in learning order |
| `docs/guides/` | where step-by-step walks through one stage of building a function go |
| `docs/concepts/` | how a part works and why |
| `docs/reference/` | lists: keys, routes, flags, codes, the ABI |
| `examples/` | runnable functions, built and tested by CI, listed in `examples/README.md` |
| `.agents/skills/` | skills for agents changing this repository; the `mfdk-` prefix is reserved and not used here |

A new page goes in the folder of its kind and into `docs/README.md`. A new
example goes into `examples/README.md`. Pages are not moved or renamed
without updating every link to them.

## Writing

[Writing](../../../AGENTS.md#writing) in AGENTS.md applies: ASCII only,
plain language, facts, a diagram for structure. In docs also:

- One idea per paragraph.
- Define a term where it first appears, or link to the page that does.
- A guide assumes no other MFDK knowledge. It names what to install, gives
  every command, and says what each step produces, so a reader can tell
  it got there.
- The text beside a diagram says the same thing more simply; it does not
  repeat the boxes.
- One place per fact. Every other page links to it.
- Cut before adding. Delete what is wrong, stale, repeated, or not needed
  to act.
- State what `main` does. No plans, no "will", no "soon". A step `main`
  cannot do yet is one line saying so, never an invented command.
- No links to design documents or chat links: the docs stand on their own.

## Correctness

- Every command on a page was run on the change's commit, and its output
  is the one the page shows.
- Every claim matches the code. Check it in the source, a test or a run.
  Leave out what cannot be checked.
- A guide's commands run in CI wherever a CI job can run them.
- A command that needs libmxl at `/opt/mxl`, the domain runtime, says so.
  Tests that need it are ignored by default with a reason that says so.

## With every change

A change that alters behaviour, a name, a flag, a default, a file layout,
an exit code, a metric or an example updates, in the same pull request:

1. every README, guide, concept or reference page, example and skill that
   states the old behaviour;
2. the index that lists a page or example it adds, moves or removes.

It deletes what became wrong or obsolete. Find what to update:

```sh
git grep -n -e '<old name>' -e '<flag>' -- '*.md' examples .agents
```

A change that adds or reshapes a guide also goes through the
`docs-cold-read` skill before it merges.

## Public repository

Docs, examples and skills follow
[This repository is public](../../../AGENTS.md#this-repository-is-public):
no vendor or product beyond the public infrastructure named there, no
private repository, environment or person, and an observation from one
run written as the general behaviour and its conditions.

## Review

A reviewer follows [references/review.md](references/review.md) on every
pull request, whether or not it touches a Markdown file.

## The lint

`scripts/docs_check.py` checks the mechanical facts only: index coverage,
relative links and anchors, ASCII, and skill frontmatter. It is a helper
of the review, not the review; a page can pass it and still be wrong,
unclear or too long. CI runs it and its tests in the `repository` job.
From the repository's root:

```sh
python3 .agents/skills/docs-upkeep/scripts/docs_check.py
python3 -m unittest discover -s .agents/skills/docs-upkeep/scripts
```

## Code health

desloppify scans code for health issues. Its language plugins, which
`desloppify langs` lists, include none for Markdown, so it does not read
the docs. Run release 1.0 on the code from the checkout's root:

```sh
uvx desloppify@1.0 exclude .claude/worktrees/
uvx desloppify@1.0 scan --path . --no-badge
```

It keeps its state in `.desloppify/`, which git ignores. The docs are held
by the review, the cold read and the lint.
