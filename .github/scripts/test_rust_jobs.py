import unittest

from rust_jobs import tested

MEMBERS = {"a", "b", "new"}


class Tested(unittest.TestCase):
    def test_a_workspace_run_takes_a_new_crate_and_leaves_the_excluded(self):
        script = "sudo prlimit --pid $$\ncargo test --workspace --exclude b --locked\n"
        self.assertEqual(tested(script, MEMBERS), {"a", "new"})

    def test_a_run_by_name_takes_the_named(self):
        self.assertEqual(tested("cargo test -p b --locked", MEMBERS), {"b"})

    def test_an_argument_that_narrows_the_run_is_refused(self):
        with self.assertRaises(ValueError):
            tested("cargo test --workspace --lib", MEMBERS)

    def test_a_name_that_is_no_member_is_refused(self):
        for args in ("--workspace --exclude 'ne*'", "-p 'ne*'", "-p gone"):
            with self.subTest(args), self.assertRaises(ValueError):
                tested(f"cargo test {args} --locked", MEMBERS)

    def test_a_script_without_a_cargo_test_is_refused(self):
        with self.assertRaises(ValueError):
            tested("true", MEMBERS)


if __name__ == "__main__":
    unittest.main()
