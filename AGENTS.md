# MFDK contributor notes

Rules for everyone who changes this repository, people and agents alike.
`CLAUDE.md` imports this file, so every harness reads the same rules.
To write a function with the MFDK instead, start with
[mfdk-new](skills/mfdk-new/SKILL.md), or with
[mfdk-port](skills/mfdk-port/SKILL.md) for one that exists already.

## This repository is public

Everything here is public: files, history, commit messages, pull request
titles and bodies, issues and review comments. None of them names

- a customer, or a vendor or commercial product other than the public
  infrastructure named below;
- a private repository, an internal tracker, or an issue or pull request
  that is not itself public;
- a deployment, an environment, a cluster or a host;
- a person, beyond git authorship;
- a secret value, or an internal store that holds one.

Open standards, open-source projects and the public infrastructure the
repository builds and publishes with, such as GitHub and the public package
and image registries, may be named. A finding from one deployment is
written up as the general behaviour it shows and the conditions that
produce it, not as the incident.

The licence texts under `images/licenses/` are third-party notices, kept
verbatim with their copyright lines.

## Worktrees

Every change is made in a git worktree of its own under
`.claude/worktrees/`, never in the main checkout, so parallel sessions and
editors cannot corrupt each other's index and branches:

```sh
git fetch origin
id=$(openssl rand -hex 4)
git worktree add .claude/worktrees/<topic>-$id -b <topic> origin/main
```

The main checkout is for reading only.

## Code

- The minimum that solves the problem: no speculative features, no
  abstraction with a single use, no configuration nobody asked for, no dead
  code, no duplicated logic, no comment that restates the code.
- Every `unsafe` block carries a `// SAFETY:` comment saying why its
  invariants hold. Generated bindings are exempt: they are regenerated,
  never edited.
- CI runs the following on amd64 and arm64; run them before pushing:

  ```sh
  cargo fmt --all --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --workspace --locked
  ```
- A code-health scan runs desloppify 1.0 from the checkout's root,
  `uvx desloppify@1.0 scan --path . --no-badge` after
  `uvx desloppify@1.0 exclude .claude/worktrees/`; `.desloppify/` holds
  its state and stays untracked.
- CI uses hosted runners only. Never register a self-hosted one here: a
  fork's pull request could run its own code on it.

## Tests

Tests at every level the code has: unit tests beside the code, integration
tests under `tests/`, doc tests on public items, and tests that call the C
ABI from C. A test fails without the change it covers and passes with it; a
test that cannot fail is fixed or removed. Tests that drift are updated in
the same change, and tests of removed behaviour are deleted.

## Writing

- ASCII only, in code, comments, documentation, commit messages and pull
  requests: `-` or `--` for dashes, straight quotes, `->` for arrows, `...`
  for an ellipsis. Only `CHANGELOG.md`, which release-please writes, is not.
- Plain language: short sentences, concrete words, facts. Say what a
  component does and what it needs, not what it should be used for. Leave
  out behaviour not verified by reading the source, running it, or an
  authoritative specification.
- A diagram instead of prose wherever structure, data flow, state or
  ordering is described: Mermaid, or an ASCII drawing in a code block.

## Documentation

- An implementer follows the skill
  [docs-upkeep](.agents/skills/docs-upkeep/SKILL.md): a change updates, in
  the same pull request, every README, guide, concept or reference page,
  example and skill it affects, removes what it made wrong, and keeps
  `docs/README.md` and `examples/README.md` complete.
- A reviewer follows its
  [review procedure](.agents/skills/docs-upkeep/references/review.md) on
  every pull request. CI's docs lint checks indexes, links, ASCII and
  skill frontmatter; it is not the review.
- A change that adds or reshapes a guide goes through
  [docs-cold-read](.agents/skills/docs-cold-read/SKILL.md) before it
  merges.

## Commits and pull requests

- Conventional Commits, `<type>(<scope>): <subject>`, with a scope matching
  the area changed; cross-cutting changes use `chore:`, `ci:`, `build:` or
  `docs:` without a scope. A breaking change carries `!` after the type or
  scope.
- Subject at most 72 characters, imperative mood; body wrapped at 72.
- The message says why the change exists; the diff shows what. Declarative
  facts, no pronouns, no account of what was tried first, no checklists,
  no emojis, no tool-authored trailers such as `Co-Authored-By:`.
- Small, focused commits and pull requests.

## Merging and releases

Pull requests are squash merged. The squashed commit takes its subject from
the pull request title and its body from the branch's commit messages.
release-please reads one changelog entry per squash, from that subject:

1. The pull request title is a Conventional Commit of a type listed in
   `.github/release-please-config.json`, at most 72 characters, its
   subject not starting upper case and not ending in a period. The
   `conventional-title` check enforces this, and the `main` ruleset
   requires it beside `ci-summary`.
2. A pull request carrying more than one release-relevant change is split,
   or its body holds a `BEGIN_COMMIT_OVERRIDE` / `END_COMMIT_OVERRIDE`
   block that also repeats the entry the title would have produced.
3. `!` is the only marker a title carries. `BREAKING CHANGE:` and
   `Release-As:` are footers, which release-please reads only at the very
   end of the squashed message, so they go in that block.

Merging a change is not a release. The release-please workflow opens or
updates a release pull request, and merging that one cuts the tag `vX.Y.Z`
and the GitHub release. Versions stay below 1.0.0 until the C ABI is
frozen. Releases are candidates, `0.1.0-rc.N`, which GitHub marks as
pre-releases; each release pull request raises N, for a breaking change
too. A `Release-As: 0.1.0` footer cuts the final one. After it a breaking
change bumps the minor version.

release-please writes `CHANGELOG.md` and the version, in
`[workspace.package]` of `Cargo.toml` and in every local package of
`Cargo.lock`; nobody edits them by hand. Every crate therefore takes
`version.workspace = true`.
