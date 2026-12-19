---
name: docs-cold-read
description: Test the MFDK docs with a cold reader, a fresh agent that has only a clean clone of a branch, follows the README and the guides in order, runs every command to its stated result and reports BLOCKER, GAP and CLARITY findings; then fix and repeat with a new reader until a round finds no gap. Use before merging a pull request that adds or reshapes a guide, when asked for a cold read or cold review of the docs, or to check that a newcomer can get started from the docs alone.
---

# Docs cold read

A cold reader is a new agent session that knows nothing about MFDK except
what a branch's docs say. It runs every command they give and reports
where a newcomer stalls. Each round has a new reader; the loop ends at
the first round with no BLOCKER and no GAP.

```mermaid
flowchart LR
  push[push the branch] --> read[new reader, round n]
  read --> found{BLOCKER or GAP?}
  found -- yes --> fix[fix, round n + 1] --> push
  found -- no --> done[review and merge]
```

## A round

1. Push the branch. The reader reads what is pushed, not a local tree.
2. Pick a scratch directory on a disk with room for a build, not a tmpfs,
   and the round number `n`, from 1.
3. Start a fresh agent, in any harness, with no memory of this repository
   or of the work on the branch, its working directory the scratch
   directory. Its whole instructions are
   [references/brief.md](references/brief.md) with `BRANCH`, `ROUND`,
   `SCRATCH` and `REPORT` filled in; `REPORT` is a file outside the clone.
4. Give it nothing else: no design notes, no earlier reports, no hint of
   known gaps.
5. When it reports, check that every cluster and container it named
   `cold-<n>` is gone.

## After a round

- Fix every BLOCKER and GAP, in the docs, or in the code where the docs
  describe what the code should do and it does not.
- Fix each CLARITY finding, or answer it in the pull request with the
  reason it stays.
- A finding the reader caused by misreading a page still counts when a
  careful newcomer could misread it the same way: reword the page.
- Push, and start round `n + 1` with a new agent. A reader that has seen
  an earlier round or the fixes is not cold.
- A round whose coverage table marks any page not covered is unfinished
  and does not count toward the stop rule.
- The pull request states how many rounds ran and the last round's counts.

Reports are not committed. They hold paths and output of the machine the
reader ran on.
