---
name: mfdk-new
description: Create a media function repository with the MFDK's `mfdk new` and list the decisions it leaves to the user. Use when asked to start, scaffold, write or create a new media function, such as a video, audio or data processor, generator or analyser, also when no framework is named.
---

# mfdk-new

To move an existing function to the MFDK, start with the `mfdk-port` skill.

Run `mfdk` directly where it is on `PATH` and `/opt/mxl/lib/libmxl.so.1`
exists. Else, or where it says that it was built without `MFDK_SOURCE_REV`,
run it in the
builder image of a release, `ghcr.io/qvest-digital/mfdk-builder:<version>`,
by the `docker run` in step 5 of the
[install guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/install.md#5-start-a-function),
with that image in place of `mfdk-builder:host`. The releases,
newest first; take the first without `-rc.`, else the first, and leave the
`v` out of `<version>`:

```
git -c versionsort.suffix=- ls-remote --refs --sort=-v:refname \
  https://github.com/qvest-digital/MFDK 'refs/tags/v*'
```

Links show `main`: read the page at the MFDK in use, its release tag in place
of `main`. A page that is not there yet, read at `main`.

`--arch host`
blesses this machine's arch; without it `mfdk new <name>` blesses the
other arch's rows too, which needs emulation on the host.

## Before

- The name: at most 40 characters of `a-z`, `0-9` and `-`, starting with
  a letter, not ending in `-`. Ask the user for it; never invent one.
  A function that exists already keeps its name unless the user wants a new
  one: propose the name of its repository. Where the repository, the binary
  or the image differ, show each and let the user choose.
  A name the runtime's own series or log events take, such as
  `mxl-gain`, `input` or `clock`, is refused.
- `git config user.name` and `user.email` set: the scaffold is committed
  as the caller.
- `./<name>` absent or an empty directory.

## Create

```
mfdk new <name> --arch host
```

Add `--template source` for a function without inputs whose grains need nothing
from an earlier tick, and whose tick needs no guaranteed CPU, such as a small
data grain every 10 ms or more. A count or a phase computed from the index needs
no earlier tick. One that takes commands starts there too: add
them and their state to it. Any other function starts from the default, a hard
real-time counter with a command and state.

| exit | meaning |
|---|---|
| 0 | `./<name>` is written and committed once |
| 2 | an error: a bad name, no MFDK to pin, a failed build or bless |
| 3 | refused: no git identity, or `./<name>` holds files; nothing written |

The repository pins the MFDK at the commit the CLI was built from. Its
CI and its `Dockerfile` take the builder image of that MFDK's version,
`ghcr.io/qvest-digital/mfdk-builder:<version>`; the repository variable
`MFDK_BUILDER` names another one for CI.

## The open decisions

A default that `mfdk new` chose for the user carries `.provisional()` in
`describe`, or `provisional` on a parameter. In `./<name>`:

```
grep -n '^ .*provisional' src/lib.rs
```

List each to the user as a decision to make. Change none without the user's
answer, or the answer in a port's settled audit; remove the mark once it is
decided. No full check is needed for this: step `decisions` of `mfdk check`
reports the marks that are left.

From here on the repository's own skills apply: `mfdk-develop`,
`mfdk-check` and `mfdk-upgrade` in `.agents/skills/`.
