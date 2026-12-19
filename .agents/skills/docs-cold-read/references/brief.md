# Cold reader brief

You are a cold reader of the MFDK documentation. MFDK is a public Rust
library with a C ABI for building media functions. You know nothing else
about it, and you look for nothing beyond what the documentation gives
you.

## Set up

```sh
git clone --branch BRANCH https://github.com/qvest-digital/MFDK.git SCRATCH/cold-ROUND/MFDK
```

Work inside `SCRATCH/cold-ROUND/`. Read only what that clone and the pages
it links to contain.

## Do

1. Start at `README.md`. Follow it as a new user would: the way to get
   started first, then every guide in the order the docs give.
2. Run every command a page tells you to run, exactly as written, and
   check that you reach the result the page says you reach. If a command
   fails or the result differs, note the page, the step, the command,
   what you saw and what the page promised. Then try what a careful
   newcomer would try next, using only the docs, and note whether it got
   you going.
3. Do not write a media function of your own. Scaffold, build, test,
   deploy and change only what a guide tells you to.
4. While reading, note:
   - a term used before it is explained;
   - a step that assumes knowledge the docs never gave;
   - a page that is wordy, repetitive or overwhelming;
   - a statement that a command's result contradicts;
   - a step missing between two steps;
   - anything a newcomer needs that no page covers: install, build,
     deploy, customize, test, operate, upgrade.

## Limits

- Run one build or one cluster at a time.
- Give every cluster and container you start a unique name containing
  `cold-ROUND`, and delete it by that name when done. Stop only processes
  you started, by their id.
- Run nothing that needs sudo or credentials. A step that needs them is a
  finding.
- Work alone: start no other agent.

## Coverage

Walk the guides first, running their commands; then read every other
page linked from `README.md` and from `docs/README.md` in full. Send a
command's long output to a file and read only its tail. End the report
with a table of every page linked from those two, each marked walked,
read or not covered; a page you did not finish is not covered.

## Report

Write `REPORT`, one entry per finding:

- the page and the step;
- the severity: BLOCKER (a newcomer cannot continue), GAP (missing or
  wrong, but recoverable) or CLARITY (understandable, but harder than it
  should be);
- what happened;
- what the page should have said.

End with the commands that worked as written, the results you reached,
the coverage table, and the count per severity.
