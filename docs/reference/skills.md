# Skills and `mfdk skills sync`

The MFDK ships five skills for the agents that work on a function, each
a `SKILL.md` with `name` and `description` frontmatter, in `skills/`,
embedded in the `mfdk` binary:

| skill | scope | job |
|---|---|---|
| `mfdk-new` | user | create a function with `mfdk new`, list its provisional decisions |
| `mfdk-port` | user | audit an existing function, in any language, move it to the MFDK and compare the two, by the guide [Port a function](../guides/port.md) |
| `mfdk-develop` | project | change a function, bless its golden rows |
| `mfdk-check` | project | run `mfdk check`, read the report, fix what fails |
| `mfdk-upgrade` | user and project | move a function to another MFDK release or commit |

```
mfdk skills sync [--user]
```

```
project, in the current directory      --user
.agents/skills/<skill>/...              $HOME/.agents/skills/<skill>/...
.claude/skills -> ../.agents/skills     (no link)
.mfdk-skills.json                       $HOME/.agents/skills/.mfdk-skills.json
```

`mfdk new` writes the project skills into the repository it scaffolds;
`mfdk skills sync` writes the ones of the `mfdk` that runs it. The user
skills are for work that starts without a function on the MFDK, or with
one at an older release. They are the machine's own copy: run
`mfdk skills sync --user` again with a newer `mfdk` to renew them. Where an
agent harness reads its personal skills from another directory, link each
skill's folder into that one.
The manifest, `mfdk-skills/v1`, holds the sha256 of each file written, by
path below the skills directory:

```json
{
  "format": "mfdk-skills/v1",
  "files": {
    "mfdk-check/SKILL.md": "sha256:..."
  }
}
```

A sync

- writes a skill file that is missing, and replaces one whose digest is
  the manifest's;
- removes a file the manifest lists that is no longer shipped, while its
  digest is the manifest's, and the directories it leaves empty;
- refuses with exit 3, before anything is written, where a file is in
  the way that it did not write: any other digest. The message names
  each such file;
- refuses with exit 3, before a skill file is read or anything is
  written, where the manifest is a symbolic link or names a path that is not below the
  skills directory, and in a project where the skills directory
  resolves outside the project; and before anything is written where a
  file it writes or removes, a directory of that file below the skills
  directory, or `.claude` for the link, is a symbolic link;
- links `.claude/skills` when nothing is at that path;
- prints every path it writes or removes, or `the skills are current`.

Sync leaves files outside both the shipped set and the manifest alone.
An invalid manifest format is an error (exit 2).

The sync loads no libmxl, so the `mfdk` of
[Install the command line](../guides/install.md#2-install-the-command-line)
runs it on the host, where `--user` writes to the user's `$HOME`.

Every `mfdk` command a skill names is parsed in the crate's tests: a
command in a code block by the parser of its verb, a command in the text
against its verb's usage. A skill naming a verb or a flag the CLI lacks fails
the build.

## Recovery

If [`mfdk check`](check.md#exit-codes) reports skills drift (exit 3),
first compare the `rev` of `mfdk` in the function's `Cargo.toml` with the
commit the `mfdk` command is built from. The message names that commit for
the `mfdk` of a builder image and any other built with
`MFDK_SOURCE_REV` set; one put in `~/.cargo/bin` by [the install
guide](../guides/install.md#2-install-the-command-line) is built from the
commit the MFDK checkout was at then. If they differ, run the `mfdk` or
the builder image of the pinned commit: a sync would write the skills of
the other one. If they are the same, run `mfdk skills sync`. If sync
refuses to overwrite a local edit, move the named file outside the skills
directory to preserve the edit, then run sync again.

If the skills step reports an error (exit 2), fix the reported path
or restore a valid `.mfdk-skills.json` before retrying.
