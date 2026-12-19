---
name: mfdk-upgrade
description: Take an MFDK version bump in a media function: sync the skills of the new pin and make `mfdk check` pass. Use when a pull request or a request moves the function's `mfdk` dependency to another commit or release.
---

# mfdk-upgrade

The `mfdk` dependency in `Cargo.toml` pins the MFDK by git at a commit.
Run with the CLI of the new pin: the builder image the CI names.

1. Write the skills the new pin ships:

   ```
   mfdk skills sync
   ```

   It prints every path it writes. It refuses with exit 3, writing
   nothing, where a file is not the copy it wrote before; report that
   file to the user instead of moving it.

2. Run the checks, as the `mfdk-check` skill says:

   ```
   mfdk check --format json
   ```

3. A golden row that differs on the new pin is a change of the
   function's output: its compute version is bumped, as the
   `mfdk-develop` skill says, and the rows blessed. Never re-bless a row
   at the same versions.

4. Commit the synced skills, `.mfdk-skills.json` and the blessed rows on
   the upgrade's branch.
