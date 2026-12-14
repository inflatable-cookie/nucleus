"""Exercise the nextest diagnostic without filling the shared volume."""
import os
import subprocess
import sys
import unittest
from pathlib import Path

WRAPPER = Path(__file__).with_name("nextest-with-temp-diagnostic.py")


class DiagnosticTest(unittest.TestCase):
    def invoke(self, message, status):
        env = dict(os.environ, NUCLEUS_TEST_TMPDIR="/fixture/test-temp")
        return subprocess.run(
            [sys.executable, str(WRAPPER), sys.executable, "-c",
             f"import sys; print({message!r}); sys.exit({status})"],
            capture_output=True, text=True, env=env, check=False,
        )

    def test_full_failure_names_folder(self):
        for message in ("No space left on device", "database or disk is full", "SQLITE_FULL"):
            with self.subTest(message=message):
                result = self.invoke(message, 1)
                self.assertEqual(result.returncode, 1)
                self.assertIn("Test temp ran out of space", result.stderr)
                self.assertIn("/fixture/test-temp", result.stderr)

    def test_io_error_is_uncertain_and_success_is_not_diagnosed(self):
        result = self.invoke("disk I/O error", 1)
        self.assertIn("may have run out", result.stderr)
        self.assertIn("/fixture/test-temp", result.stderr)
        self.assertEqual(self.invoke("No space left on device", 0).stderr, "")
        self.assertEqual(self.invoke("unrelated failure", 1).stderr, "")


if __name__ == "__main__":
    unittest.main()
