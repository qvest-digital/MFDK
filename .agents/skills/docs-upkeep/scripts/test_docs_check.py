import contextlib
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path, PurePosixPath

from docs_check import anchors, main, problems, tree

SKILL = "---\nname: {name}\ndescription: {description}\n---\n\n# Skill\n"


def repo(files: dict[str, str | bytes]) -> tuple[Path, list[PurePosixPath]]:
    """A tree at a fresh root holding files, and its file list."""
    root = Path(tempfile.mkdtemp())
    for path, content in files.items():
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            (root / path).write_bytes(content)
        else:
            (root / path).write_text(content)
    return root, sorted(PurePosixPath(p) for p in files)


def messages(files: dict[str, str | bytes]) -> list[str]:
    root, listed = repo(files)
    return [f"{f}:{line}: {m}" for f, line, m in problems(root, listed)]


class Indexes(unittest.TestCase):
    def test_a_docs_page_missing_from_the_map_fails(self):
        self.assertEqual(
            messages({
                "docs/README.md": "- [A](concepts/a.md)\n",
                "docs/concepts/a.md": "# A\n",
                "docs/guides/b.md": "# B\n",
            }),
            ["docs/README.md:0: docs/guides/b.md is not linked from docs/README.md"],
        )

    def test_an_example_missing_from_its_index_fails(self):
        files = {
            "examples/README.md": "- [one](one/)\n",
            "examples/one/Cargo.toml": "",
            "examples/two/Cargo.toml": "",
            "examples/two/src/lib.rs": "",
        }
        self.assertEqual(
            messages(files),
            ["examples/README.md:0: examples/two is not linked from examples/README.md"],
        )
        files["examples/README.md"] += "- [two](two/src/lib.rs)\n"
        self.assertEqual(messages(files), [])


class Links(unittest.TestCase):
    def test_a_link_to_a_missing_file_fails(self):
        self.assertEqual(
            messages({"README.md": "See [x](docs/x.md) and [y][y].\n\n[y]: y.md\n", "y.md": ""}),
            ["README.md:1: docs/x.md: no docs/x.md"],
        )

    def test_code_urls_and_directories_are_not_files_to_find(self):
        self.assertEqual(
            messages({
                "README.md": (
                    "`[a](missing.md)` and [web](https://example.org/x.md)\n"
                    "[mail](mailto:a@example.org) [dir](crates/)\n"
                    "```md\n[b](missing.md)\n```\n"
                ),
                "crates/a/Cargo.toml": "",
            }),
            [],
        )

    def test_a_link_leaving_the_repository_fails(self):
        self.assertEqual(
            messages({"docs/a.md": "[up](../../x.md)\n", "docs/README.md": "[a](a.md)\n"}),
            ["docs/a.md:1: ../../x.md leaves the repository"],
        )

    def test_a_fragment_names_a_heading(self):
        files = {
            "docs/README.md": "[a](a.md#the-mfdkrun-call) [b](a.md#notes-1) [c](#map)\n\n# Map\n",
            "docs/a.md": "# The `mfdk::run` call\n\n## Notes\n\n## Notes\n",
        }
        self.assertEqual(messages(files), [])
        files["docs/README.md"] = "[a](a.md#run) [c](#nowhere)\n"
        self.assertEqual(
            messages(files),
            [
                "docs/README.md:1: a.md#run: no heading #run in docs/a.md",
                "docs/README.md:1: #nowhere: no heading #nowhere in docs/README.md",
            ],
        )

    def test_a_heading_inside_a_fence_has_no_anchor(self):
        self.assertEqual(anchors("```sh\n# not a heading\n```\n# Real\n"), {"real"})


class Ascii(unittest.TestCase):
    def test_a_non_ascii_line_fails_and_a_binary_file_is_skipped(self):
        self.assertEqual(
            messages({
                "a.rs": "fn main() {}\n// a \u2014 dash\n",
                "b.png": b"\x89PNG\0\xff",
            }),
            ["a.rs:2: not ASCII"],
        )

    def test_only_the_generated_changelog_may_hold_non_ascii(self):
        line = "### \u26a0 BREAKING CHANGES\n"
        self.assertEqual(
            messages({"CHANGELOG.md": line, "docs/README.md": line}),
            ["docs/README.md:1: not ASCII"],
        )

    def test_a_symlink_is_skipped(self):
        root, listed = repo({".agents/skills/x/notes.txt": "x\n"})
        (root / ".claude").mkdir()
        os.symlink("../.agents/skills", root / ".claude" / "skills")
        self.assertEqual(problems(root, listed + [PurePosixPath(".claude/skills")]), [])


class Skills(unittest.TestCase):
    def test_a_skill_named_as_its_directory_passes(self):
        self.assertEqual(
            messages({".agents/skills/docs-upkeep/SKILL.md": SKILL.format(
                name="docs-upkeep", description="Keeps the docs.")}),
            [],
        )

    def test_a_name_other_than_the_directory_fails(self):
        self.assertEqual(
            messages({".agents/skills/docs/SKILL.md": SKILL.format(
                name="doc", description="Keeps the docs.")}),
            [".agents/skills/docs/SKILL.md:1: name 'doc' is not the directory 'docs'"],
        )

    def test_the_shipped_prefix_and_a_bad_name_fail(self):
        self.assertEqual(
            messages({
                ".agents/skills/mfdk-x/SKILL.md": SKILL.format(name="mfdk-x", description="d"),
                ".agents/skills/Bad--name/SKILL.md": SKILL.format(name="Bad--name", description="d"),
            }),
            [
                ".agents/skills/Bad--name/SKILL.md:1: 'Bad--name' is not 1-64 lowercase "
                "letters, digits and single hyphens",
                ".agents/skills/mfdk-x/SKILL.md:1: 'mfdk-x' takes the reserved prefix mfdk-",
            ],
        )

    def test_a_folded_description_over_1024_characters_fails(self):
        long = "\n".join("  " + "w" * 99 for _ in range(11))
        self.assertEqual(
            messages({".agents/skills/x/SKILL.md": f"---\nname: x\ndescription: >\n{long}\n---\n"}),
            [".agents/skills/x/SKILL.md:1: description holds 1099 characters, not 1 to 1024"],
        )

    def test_no_frontmatter_fails(self):
        self.assertEqual(
            messages({".agents/skills/x/SKILL.md": "# x\n"}),
            [".agents/skills/x/SKILL.md:1: no frontmatter"],
        )


class Tree(unittest.TestCase):
    def test_untracked_files_count_and_ignored_ones_do_not(self):
        root, _ = repo({".gitignore": "target/\n", "a.md": "", "target/b.md": ""})
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        self.assertEqual(tree(root), [PurePosixPath(".gitignore"), PurePosixPath("a.md")])

    def test_a_directory_outside_git_fails_without_a_traceback(self):
        root = Path(tempfile.mkdtemp())
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(main(["docs_check.py", str(root)]), 1)
        self.assertEqual(out.getvalue(), f"::error::{root} is not a git checkout\n")


if __name__ == "__main__":
    unittest.main()
