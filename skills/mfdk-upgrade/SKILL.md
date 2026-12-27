---
name: mfdk-upgrade
description: Take an MFDK version bump in a media function, sync the skills of the new pin and make `mfdk check` pass. Use when a pull request or a request moves the function's `mfdk` dependency to another commit or release.
---

# mfdk-upgrade

The `mfdk` dependency in `Cargo.toml` pins the MFDK by git at a commit.
Run with the CLI of the new pin: the builder image of its version for a
release commit, else the one the repository variable `MFDK_BUILDER`
names or, while none is published, a local one built as step 2 of the
MFDK's `docs/guides/upgrade.md` says.

1. Move the pin, unless the pull request already has: the `rev` of the
   `mfdk` dependency in `Cargo.toml`, then

   ```
   cargo update -p mfdk
   ```

2. Write the skills the new pin ships:

   ```
   mfdk skills sync
   ```

   It prints every path it writes. It refuses with exit 3, writing
   nothing, where a file is not the copy it wrote before; report that
   file to the user instead of moving it.

3. List the breaking commits between the two pins, in the MFDK's
   repository, and apply what each one's message, `git show -s
   <commit>`, says, oldest first:

   ```
   git log --reverse --oneline <old>..<new> | grep '!:'
   ```

4. Carry the template changes. `mfdk new` wrote the workspace settings
   in `Cargo.toml`, `Dockerfile`, `.github/workflows/`,
   `rust-toolchain.toml` and `compute/clippy.toml` from the MFDK at the
   old pin. Each takes what the MFDK changed in it
   between the two pins, keeping the function's own edits: the image
   tags in the CI jobs and the `Dockerfile` name the new version, and the
   release workflow the new commit. The MFDK's `docs/guides/upgrade.md`
   lists the files and the commands.

5. Run the checks, as the `mfdk-check` skill says:

   ```
   mfdk check --format json
   ```

6. A golden row that differs on the new pin is a change of the
   function's output: its compute version is bumped, as the
   `mfdk-develop` skill says, and the rows blessed. Never re-bless a row
   at the same versions. Tell the user what a running set then
   [needs](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/upgrade.md#a-running-set).

7. Commit the synced skills, `.mfdk-skills.json`, the template changes
   and the blessed rows on the upgrade's branch.
