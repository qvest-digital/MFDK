import unittest

from content_pins import mismatches

PIN = {"libm": {"version": "0.2.16", "checksum": "ab" * 32}}


def lock(*packages: tuple[str, str, str]) -> dict:
    return {"package": [{"name": n, "version": v, "checksum": c} for n, v, c in packages]}


class Mismatches(unittest.TestCase):
    def test_the_pinned_version_and_checksum_pass(self):
        self.assertEqual(mismatches(PIN, lock(("libm", "0.2.16", "ab" * 32))), [])

    def test_another_version_fails(self):
        self.assertTrue(mismatches(PIN, lock(("libm", "0.2.15", "ab" * 32))))

    def test_another_checksum_fails(self):
        self.assertTrue(mismatches(PIN, lock(("libm", "0.2.16", "cd" * 32))))

    def test_a_second_version_beside_the_pin_fails(self):
        both = lock(("libm", "0.2.16", "ab" * 32), ("libm", "0.1.4", "cd" * 32))
        self.assertTrue(mismatches(PIN, both))

    def test_a_pin_missing_from_the_lock_fails(self):
        self.assertTrue(mismatches(PIN, lock(("other", "1.0.0", "ab" * 32))))


if __name__ == "__main__":
    unittest.main()
