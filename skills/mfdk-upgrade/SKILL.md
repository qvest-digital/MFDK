---
name: mfdk-upgrade
description: Move a media function built on the MFDK to a newer MFDK release - find the releases, read the breaking changes, move the pin, the images and the template files, and make `mfdk check` pass. Use when asked to update, upgrade, bump or bring up to date a media function whose `Cargo.toml` depends on `mfdk`, also when the MFDK is not named, to take a new MFDK release or release candidate, or when a pull request moves the `mfdk` dependency.
---

# mfdk-upgrade

Work on a branch at the root of the function's checkout, where `Cargo.toml`
holds the `mfdk` dependency: `rev` pins the MFDK at a commit.

Take `mfdk` from the MFDK the function moves to: another one writes its own
skills and fails the check. Run it directly where that one is on `PATH`,
else by
[this `docker run`](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/check.md#in-the-builder-image)
with `ghcr.io/qvest-digital/mfdk-builder:<version>` as the image. A commit
that is no release has no published images: follow the
[upgrade guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/upgrade.md),
which builds them. Links show `main`: read the page at the MFDK in use, the
commit `<new>` below in place of `main`. A page that is not there yet, read at
`main`.

1. Find both releases, in a clone of the MFDK outside the function,
   `<mfdk>` below:

   ```
   git clone https://github.com/qvest-digital/MFDK <mfdk>
   git -C <mfdk> tag --points-at <old>
   git -C <mfdk> -c versionsort.suffix=- tag -l 'v*' --sort=-v:refname
   ```

   The second command prints the pinned release, or nothing for a commit
   between releases. The third lists the releases, newest first, a
   candidate `-rc.N` after its final one. Take the release the request or
   the pull request names, else the newest; from a final release to a
   candidate only if the user says so.

   Below, `<old>` is the pinned `rev`; on a branch that already moved the
   pin, the one in `Cargo.toml` at the merge base with the default branch.
   `<new>` is the commit `git -C <mfdk> rev-parse 'v<version>^{commit}'`
   prints. Stop and ask the user unless this exits 0, as the move would
   otherwise leave out commits the function has:

   ```
   git -C <mfdk> merge-base --is-ancestor <old> <new>
   ```

   A tag can be there before its images. Both of these must answer:

   ```
   docker buildx imagetools inspect ghcr.io/qvest-digital/mfdk-builder:<version>
   docker buildx imagetools inspect ghcr.io/qvest-digital/mfdk-runtime:<version>
   ```

   Before going on, read this skill as the new release ships it. The copy in
   the function is the old release's until step 5:

   ```
   git -C <mfdk> show <new>:skills/mfdk-upgrade/SKILL.md
   ```

   Where it differs from this text, follow it from here on, with the clone,
   `<old>` and `<new>` already found. Where it is the same, go on.

2. Read what changed. The first command prints the notes of every release
   in between, the second the breaking commits, oldest first;
   `git -C <mfdk> show -s <commit>` prints what one says:

   ```
   git -C <mfdk> diff <old> <new> -- CHANGELOG.md
   git -C <mfdk> log --reverse --oneline <old>..<new> | grep '!:'
   ```

   Tell the user which ones touch this function, and apply those.

3. Move the pin, unless the pull request already has:

   - `Cargo.toml`: the `rev` of each `mfdk` entry, one in
     `[dev-dependencies]` too, and the version in the comment behind it, then
     `cargo update -p mfdk`;
   - `Dockerfile`: the tags of `BUILDER` and `RUNTIME`;
   - `.github/workflows/ci.yml`: the builder's tag, in both jobs;
   - `.github/workflows/release.yml`: the commit and the version comment of
     `function-release.yml`.

   The repository variables `MFDK_BUILDER` and `MFDK_RUNTIME` override those
   tags in CI: have the user remove or move one that is set.

4. Carry the template changes. `mfdk new` wrote the function's files from the
   MFDK at the old pin; this shows what changed in them since:

   ```
   git -C <mfdk> diff <old> <new> -- crates/mfdk-cli/templates \
     crates/mfdk-lint/compute/clippy.toml rust-toolchain.toml
   ```

   Apply it, keeping the function's own edits. Where the function's
   `Cargo.toml` says `template = "source"` below `[package.metadata.mfdk]`, a
   file below `templates/source/` replaces the one at the same path below
   `templates/rust/`; without that record leave out `templates/source/`.
   `Cargo.toml.in` is `Cargo.toml`, its name up to 0.1.0-rc.5. The
   [upgrade guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/upgrade.md#3-carry-the-template-changes)
   says which file each one is and what the placeholders stand for.

5. Write the skills the new release ships:

   ```
   mfdk skills sync
   ```

   It prints every path it writes or removes. It refuses with exit 3,
   writing nothing, where a file is not the copy it wrote before; report
   that file to the user instead of moving it.

6. Test, then run the checks, as the `mfdk-check` skill now in
   `.agents/skills/` says:

   ```
   cargo fmt --check
   cargo test --locked
   mfdk check --format json
   ```

   Where the host has no toolchain, the `docker run` above takes the cargo
   commands too, in place of its `mfdk check --format json`.

   A failing `mfdk_descriptor_is_current` means that the new MFDK writes the
   descriptor or the lock otherwise: `MFDK_BLESS=1 cargo test --locked`
   rewrites both. Read their diff.

7. A golden row that differs at the same versions is a change of the
   function's output: its compute version is bumped, as the `mfdk-develop`
   skill says, and the rows blessed. Never re-bless a row at the same
   versions. Tell the user what a running set then
   [needs](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/upgrade.md#a-running-set).

8. Build the image and let it check itself, which prints nothing and exits 0:

   ```
   docker build -t <name>:local .
   docker run --rm <name>:local --mfdk-selfcheck
   ```

   For a commit that is no release, name its images with `--build-arg`, as the
   [upgrade guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/upgrade.md#7-commit-and-build-the-image)
   does.

9. Commit the pin, `Cargo.lock`, the synced skills, `.mfdk-skills.json`, the
   template changes, the descriptor, the lock and the blessed rows.
