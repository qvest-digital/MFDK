# Skills and `mfdk skills sync`

The MFDK ships four skills for the agents that work on a function, each
a `SKILL.md` with `name` and `description` frontmatter, in `skills/`,
embedded in the `mfdk` binary:

| skill | scope | job |
|---|---|---|
| `mfdk-new` | user | create a function with `mfdk new`, list its provisional decisions |
| `mfdk-develop` | project | change or port a function, bless its golden rows; `references/port.md` for a port |
| `mfdk-check` | project | run `mfdk check`, read the report, fix what fails |
| `mfdk-upgrade` | project | take a bump of the `mfdk` dependency |

```
mfdk skills sync [--user]
```

```
project, in the current directory      --user
.agents/skills/<skill>/...              $HOME/.agents/skills/mfdk-new/...
.claude/skills -> ../.agents/skills     (no link)
.mfdk-skills.json                       $HOME/.agents/skills/.mfdk-skills.json
```

`mfdk new` writes the project skills into the repository it scaffolds;
`mfdk skills sync` writes the ones of the `mfdk` that runs it. The
manifest, `mfdk-skills/v1`, holds the sha256 of each file written, by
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
- links `.claude/skills` when nothing is at that path;
- prints every path it writes or removes, or `the skills are current`.

Files beside the shipped ones, such as a user's own skills, are never
read or touched.

`mfdk check` refuses with exit 3 while a project skill or the manifest
differs from what this `mfdk` ships (MFDK-SKL-001), and runs no other
step ([`mfdk check`](check.md)).

Every `mfdk` command a skill names is parsed in the crate's tests: a
command in a code block by the parser of its verb, a command in the text
against the usage. A skill naming a verb or a flag the CLI lacks fails
the build.
