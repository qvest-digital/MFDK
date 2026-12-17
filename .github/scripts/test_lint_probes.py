import json
import unittest

from lint_probes import entries, flagged

PROBE = "src/lib.rs"


def message(text: str, file: str = PROBE, code: str = "clippy::disallowed_methods") -> str:
    return json.dumps(
        {
            "reason": "compiler-message",
            "message": {"message": text, "code": {"code": code}, "spans": [{"file_name": file}]},
        }
    )


class LintProbes(unittest.TestCase):
    def test_entries_take_every_kind(self):
        config = {
            "disallowed-methods": [{"path": "std::thread::sleep", "reason": "r"}],
            "disallowed-macros": [{"path": "std::format"}],
            "disallowed-types": [{"path": "std::sync::Mutex"}],
            "msrv": "1.0",
        }
        self.assertEqual(
            entries(config, "x86_64"),
            {("method", "std::thread::sleep"), ("macro", "std::format"), ("type", "std::sync::Mutex")},
        )

    def test_an_arch_only_entry_counts_on_its_arch(self):
        config = {
            "disallowed-macros": [
                {"path": "std::is_x86_feature_detected"},
                {"path": "std::arch::is_aarch64_feature_detected"},
            ]
        }
        self.assertEqual(entries(config, "x86_64"), {("macro", "std::is_x86_feature_detected")})
        self.assertEqual(entries(config, "aarch64"), {("macro", "std::arch::is_aarch64_feature_detected")})

    def test_an_arch_module_counts_on_its_arch(self):
        config = {
            "disallowed-methods": [
                {"path": "std::arch::x86_64::_mm_rcp_ps"},
                {"path": "f32::sin"},
            ]
        }
        self.assertEqual(
            entries(config, "x86_64"),
            {("method", "std::arch::x86_64::_mm_rcp_ps"), ("method", "f32::sin")},
        )
        self.assertEqual(entries(config, "aarch64"), {("method", "f32::sin")})

    def test_only_disallowed_lints_in_the_probe_count(self):
        lines = [
            message("use of a disallowed method `std::thread::sleep`"),
            message("use of a disallowed type `std::sync::Mutex`", code="clippy::disallowed_types"),
            message("use of a disallowed method `libc::stat`", file="crates/mfdk-rt/src/lane.rs"),
            message("useless use of `format!`", code="clippy::useless_format"),
            json.dumps({"reason": "build-finished", "success": True}),
        ]
        self.assertEqual(flagged(lines, PROBE), {("method", "std::thread::sleep"), ("type", "std::sync::Mutex")})


if __name__ == "__main__":
    unittest.main()
