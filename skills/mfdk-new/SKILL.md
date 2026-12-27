---
name: mfdk-new
description: Create a media function repository with the MFDK's `mfdk new` and list the decisions it leaves to the user. Use when asked to start, scaffold or create a new media function with the MFDK.
---

# mfdk-new

`mfdk` runs in the MFDK builder image, `ghcr.io/qvest-digital/mfdk-builder`:
it holds the CLI and the domain runtime that golden mode loads. No image
is published yet: build it by step 5 of the
[install guide](https://github.com/qvest-digital/MFDK/blob/main/docs/guides/install.md#5-start-a-function),
and use the `docker run` there. That builder holds this machine's arch
alone, so it needs `--arch host`. A builder with both arches takes
`mfdk new <name>`, which blesses the other arch's rows under emulation.

## Before

- The name: at most 40 characters of `a-z`, `0-9` and `-`, starting with
  a letter, not ending in `-`. Ask the user for it; never invent one.
  A name the runtime's own series or log events take, such as
  `mxl-gain`, `input` or `clock`, ends with exit 2 and `error: test
  failed`, which does not name the cause.
- `git config user.name` and `user.email` set: the scaffold is committed
  as the caller.
- `./<name>` absent or an empty directory.

## Create

```
mfdk new <name> --arch host
```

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

In `./<name>`, by the `docker run` of
[`mfdk check`](https://github.com/qvest-digital/MFDK/blob/main/docs/reference/check.md#in-the-builder-image):

```
mfdk check --format json
```

With no remote yet, the check compares with the local `main` and says
so in a `review` finding.

The result of step `decisions` is `skip` with reason `provisional` while
a default `mfdk new` chose is still marked: its `observed` names each by
JSON pointer into `mfdk.descriptor.json`. List them to the user as the
decisions to make. Change none without the user's answer; each is a
`.provisional()` in `src/lib.rs`'s `describe`, removed once decided.

From here on the repository's own skills apply: `mfdk-develop`,
`mfdk-check` and `mfdk-upgrade` in `.agents/skills/`.
