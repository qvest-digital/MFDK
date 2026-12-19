# Reviewing a pull request's docs

Run on every pull request. The rules are in [SKILL.md](../SKILL.md); this
is the order to apply them in.

1. **Read the diff and every page it affects.** Affected pages are those
   the diff changes and those that state what it changes. Find the second
   kind with `git grep` on each name, flag, key, metric and exit code the
   diff adds, renames or removes, across `*.md`, `examples/` and
   `.agents/`.
2. **Judge each page against the rules.**
   - A newcomer can follow it: terms defined or linked, no step missing,
     each step says what it produces.
   - It is concise: nothing a reader does not need to act or understand.
   - It is not duplicated: each fact in one place, the rest links.
   - It is structured: the right folder, in its index, a diagram where
     structure, flow, state or order is complex.
   - Nothing in it became wrong: each claim matches the code at the head
     of the branch, and nothing removed is still described.
   - It follows the public repository rule.
3. **Run the commands of every changed guide and example page**, from a
   clean checkout of the branch, and check each stated result.
4. **Run the lint**, `python3 .agents/skills/docs-upkeep/scripts/docs_check.py`.
   A pass says only that indexes, links, ASCII and frontmatter hold.
5. **Report findings by severity**, each with the file and line, what is
   wrong, and the fix:

   | severity | meaning |
   |---|---|
   | BLOCKER | wrong, unrunnable, or breaks the public repository rule |
   | GAP | an affected page not updated, a missing step, a page missing from its index |
   | CLARITY | correct but wordy, duplicated, unclear or badly placed |

   A pull request with a BLOCKER or a GAP does not merge. A review that
   finds nothing says so, and names the commands it ran.
