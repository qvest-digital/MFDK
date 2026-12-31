"""A lint of the mechanical facts about the docs. It is a helper of the
docs-upkeep review, not the review: it cannot tell whether a page is
right, clear or short. It fails when

- a Markdown file under docs/ is not linked from docs/README.md, or an
  example, a directory under examples/ with a Cargo.toml, is not linked
  from examples/README.md;
- a relative link in a Markdown file names no file or directory of the
  tree, or its #fragment no heading of the Markdown file it names;
- a text file is not ASCII; a file holding a NUL byte is binary, and
  release-please writes CHANGELOG.md with a warning sign;
- a skill under .agents/skills/ has no frontmatter, its name is not its
  directory's, 1 to 64 lowercase letters, digits and single hyphens, or
  takes the reserved prefix mfdk-, or its description
  does not hold 1 to 1024 characters.

The tree is what git tracks plus untracked files it does not ignore.

Usage, from the repository's root: docs_check.py [ROOT]
"""

import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

DESCRIPTION_MAX = 1024
SKILL_NAME = re.compile(r"[a-z0-9]+(-[a-z0-9]+)*")
FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})")
HEADING = re.compile(r"^ {0,3}#{1,6}[ \t]+(.*?)(?:[ \t]+#+)?[ \t]*$")
CODE_SPAN = re.compile(r"(`+)(.+?)\1")
INLINE_LINK = re.compile(r"!?\[(?:[^\]\\]|\\.)*\]\(\s*(<[^>]*>|[^\s)]+)(?:\s+[^)]*)?\)")
REFERENCE = re.compile(r"^ {0,3}\[[^\]]+\]:\s*(<[^>]*>|\S+)")
SCHEME = re.compile(r"[a-zA-Z][a-zA-Z0-9+.-]*:")


def tree(root: Path) -> list[PurePosixPath]:
    """The tracked and unignored untracked files under root."""
    out = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        check=True, stdout=subprocess.PIPE,
    ).stdout
    return sorted({PurePosixPath(p) for p in out.decode().split("\0") if p})


def unfenced(text: str) -> list[tuple[int, str]]:
    """The numbered lines of a Markdown text outside fenced code blocks."""
    lines, fence = [], None
    for number, line in enumerate(text.splitlines(), 1):
        m = FENCE.match(line)
        if fence:
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence):
                fence = None
        elif m:
            fence = m.group(1)
        else:
            lines.append((number, line))
    return lines


def slug(heading: str) -> str:
    """GitHub's anchor for a heading's text."""
    text = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    text = CODE_SPAN.sub(r"\2", text).replace("*", "").lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def anchors(text: str) -> set[str]:
    """The anchors of a Markdown text's headings, a repeated one numbered
    as GitHub numbers it."""
    seen: dict[str, int] = {}
    out = set()
    for _, line in unfenced(text):
        m = HEADING.match(line)
        if not m:
            continue
        base = slug(m.group(1))
        n = seen.get(base, 0)
        seen[base] = n + 1
        out.add(base if n == 0 else f"{base}-{n}")
    return out


def links(text: str) -> list[tuple[int, str]]:
    """The numbered targets of a Markdown text's inline links and link
    reference definitions."""
    out = []
    for number, line in unfenced(text):
        line = CODE_SPAN.sub("", line)
        targets = [m.group(1) for m in INLINE_LINK.finditer(line)]
        if m := REFERENCE.match(line):
            targets.append(m.group(1))
        out.extend((number, t.strip("<>")) for t in targets)
    return out


def frontmatter(text: str) -> dict[str, str] | None:
    """The top-level scalar keys of a leading YAML frontmatter block, with
    folded and literal block scalars joined; None without one."""
    lines = text.splitlines()
    if not lines or lines[0] != "---":
        return None
    try:
        end = lines.index("---", 1)
    except ValueError:
        return None
    keys: dict[str, str] = {}
    key, block = None, []
    for line in lines[1:end] + ["end:"]:
        if key and (line.startswith((" ", "\t")) or not line.strip()):
            block.append(line.strip())
            continue
        if key:
            keys[key] = " ".join(b for b in block if b)
            key = None
        m = re.match(r"([A-Za-z_][\w-]*):\s*(.*)$", line)
        if not m:
            continue
        name, value = m.groups()
        if value in (">", "|", ">-", "|-"):
            key, block = name, []
        else:
            keys[name] = value.strip().strip("\"'")
    return keys


def problems(root: Path, files: list[PurePosixPath]) -> list[tuple[PurePosixPath, int, str]]:
    """Each problem of the tree as (file, line, message); line 0 is the
    whole file."""
    out = []
    present = set(files)
    dirs = {d for f in files for d in f.parents}
    texts: dict[PurePosixPath, str] = {}

    for f in files:
        path = root / f
        if path.is_symlink() or not path.is_file():
            continue
        data = path.read_bytes()
        if b"\0" in data:
            continue
        for number, line in enumerate(data.split(b"\n"), 1):
            if any(b > 0x7F for b in line) and str(f) != "CHANGELOG.md":
                out.append((f, number, "not ASCII"))
                break
        if f.suffix == ".md":
            texts[f] = data.decode("utf-8", errors="replace")

    linked: dict[PurePosixPath, set[PurePosixPath]] = {}
    for f, text in texts.items():
        for number, target in links(text):
            if target.startswith("//") or SCHEME.match(target):
                continue
            path, _, fragment = target.partition("#")
            normal = _normal(f.parent / path) if path else str(f)
            if normal is None:
                out.append((f, number, f"{target} leaves the repository"))
                continue
            resolved = PurePosixPath(normal)
            if resolved not in present and resolved not in dirs:
                out.append((f, number, f"{target}: no {resolved}"))
                continue
            linked.setdefault(f, set()).add(resolved)
            if fragment and resolved.suffix == ".md" and resolved in texts:
                if fragment not in anchors(texts[resolved]):
                    out.append((f, number, f"{target}: no heading #{fragment} in {resolved}"))

    for index, members in (
        (PurePosixPath("docs/README.md"),
         [f for f in texts if f.parts[0] == "docs" and f != PurePosixPath("docs/README.md")]),
        (PurePosixPath("examples/README.md"),
         [f.parent for f in files if len(f.parts) == 3 and f.parts[0] == "examples"
          and f.name == "Cargo.toml"]),
    ):
        if not members:
            continue
        reached = linked.get(index, set())
        for member in sorted(members):
            if not any(r == member or member in r.parents for r in reached):
                out.append((index, 0, f"{member} is not linked from {index}"))

    for f in files:
        if len(f.parts) != 4 or f.parts[:2] != (".agents", "skills") or f.name != "SKILL.md":
            continue
        meta = frontmatter(texts.get(f, ""))
        directory = f.parts[2]
        if meta is None:
            out.append((f, 1, "no frontmatter"))
            continue
        if meta.get("name") != directory:
            out.append((f, 1, f"name {meta.get('name')!r} is not the directory {directory!r}"))
        if not SKILL_NAME.fullmatch(directory) or len(directory) > 64:
            out.append((f, 1, f"{directory!r} is not 1-64 lowercase letters, digits and single hyphens"))
        if directory.startswith("mfdk-"):
            out.append((f, 1, f"{directory!r} takes the reserved prefix mfdk-"))
        description = meta.get("description", "")
        if not 1 <= len(description) <= DESCRIPTION_MAX:
            out.append((f, 1, f"description holds {len(description)} characters, not 1 to {DESCRIPTION_MAX}"))

    return out


def _normal(path: PurePosixPath) -> str | None:
    """path with . and .. resolved, or None when it climbs above the root."""
    parts: list[str] = []
    for part in path.parts:
        if part == "..":
            if not parts:
                return None
            parts.pop()
        elif part != ".":
            parts.append(part)
    return "/".join(parts) or "."


def main(argv: list[str]) -> int:
    root = Path(argv[1]) if len(argv) > 1 else Path()
    try:
        files = tree(root)
    except (OSError, subprocess.CalledProcessError):
        print(f"::error::{root} is not a git checkout")
        return 1
    found = problems(root, files)
    for f, line, message in found:
        where = f"file={f},line={line}" if line else f"file={f}"
        print(f"::error {where}::{f}:{line}: {message}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
