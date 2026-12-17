import subprocess
import tempfile
import unittest
from pathlib import Path

from crate_versions import offenders


def workspace(crates: dict[str, str], members: str = '["crates/*"]') -> Path:
    """A workspace with a library crate at root/<path> per entry of crates."""
    root = Path(tempfile.mkdtemp())
    (root / "Cargo.toml").write_text(
        f'[workspace]\nmembers = {members}\nresolver = "3"\n'
        '[workspace.package]\nversion = "0.0.0"\n'
    )
    for path, package in crates.items():
        (root / path / "src").mkdir(parents=True)
        (root / path / "src" / "lib.rs").write_text("")
        (root / path / "Cargo.toml").write_text(package)
    return root


class Offenders(unittest.TestCase):
    def test_every_spelling_of_the_inherited_version_passes(self):
        root = workspace({
            "crates/dotted": '[package]\nname = "dotted"\nversion.workspace = true\n',
            "crates/inline": '[package]\nname = "inline"\nversion = { workspace = true }\n',
            "crates/table": '[package]\nname = "table"\n[package.version]\nworkspace = true\n',
        })
        self.assertEqual(offenders(root), [])

    def test_a_version_of_its_own_fails(self):
        root = workspace({
            "crates/inherits": '[package]\nname = "inherits"\nversion.workspace = true\n',
            "crates/literal": '[package]\nname = "literal"\nversion = "0.1.0"\n',
            "crates/none": '[package]\nname = "none"\n',
        })
        self.assertEqual(
            offenders(root),
            [Path("crates", name, "Cargo.toml") for name in ("literal", "none")],
        )

    def test_a_member_outside_crates_is_checked(self):
        root = workspace(
            {
                "crates/inherits": '[package]\nname = "inherits"\nversion.workspace = true\n',
                "examples/own": '[package]\nname = "own"\nversion = "0.1.0"\n',
            },
            members='["crates/*", "examples/*"]',
        )
        self.assertEqual(offenders(root), [Path("examples", "own", "Cargo.toml")])

    def test_a_manifest_cargo_refuses_fails(self):
        root = workspace({
            "crates/off": '[package]\nname = "off"\nversion.workspace = false\n',
        })
        with self.assertRaises(subprocess.CalledProcessError):
            offenders(root)

    def test_no_workspace_fails(self):
        with self.assertRaises(subprocess.CalledProcessError):
            offenders(Path(tempfile.mkdtemp()))


if __name__ == "__main__":
    unittest.main()
