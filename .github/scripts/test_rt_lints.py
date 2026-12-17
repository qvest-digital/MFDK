import json
import unittest

from rt_lints import PROBE, entries, flagged


def message(text: str, file: str = PROBE, code: str = "clippy::disallowed_methods") -> str:
    return json.dumps(
        {
            "reason": "compiler-message",
            "message": {"message": text, "code": {"code": code}, "spans": [{"file_name": file}]},
        }
    )


class RtLints(unittest.TestCase):
    def test_entries_take_every_kind(self):
        config = {
            "disallowed-methods": [{"path": "std::thread::sleep", "reason": "r"}],
            "disallowed-macros": [{"path": "std::format"}],
            "disallowed-types": [{"path": "std::sync::Mutex"}],
            "msrv": "1.0",
        }
        self.assertEqual(
            entries(config),
            {("method", "std::thread::sleep"), ("macro", "std::format"), ("type", "std::sync::Mutex")},
        )

    def test_only_disallowed_lints_in_the_probe_count(self):
        lines = [
            message("use of a disallowed method `std::thread::sleep`"),
            message("use of a disallowed type `std::sync::Mutex`", code="clippy::disallowed_types"),
            message("use of a disallowed method `libc::stat`", file="crates/mfdk-rt/src/lane.rs"),
            message("useless use of `format!`", code="clippy::useless_format"),
            json.dumps({"reason": "build-finished", "success": True}),
        ]
        self.assertEqual(flagged(lines), {("method", "std::thread::sleep"), ("type", "std::sync::Mutex")})


if __name__ == "__main__":
    unittest.main()
