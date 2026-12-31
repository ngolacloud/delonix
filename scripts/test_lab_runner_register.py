#!/usr/bin/env python3
"""The lab runner registration refuses a host that is not Linux, untouched.

Run on macOS it asked for the administrator's password, wrote a systemd drop-in
under /etc, and failed at the first `systemctl`.
"""

import os
import pathlib
import subprocess
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).with_name("lab_runner_register.sh")


def run(system, *args):
    """The script on a host whose `uname -s` is `system`; and whether it used sudo."""
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        used = tmp / "sudo-was-used"
        for name, body in {
            "uname": f"echo {system}",
            "sudo": f"touch '{used}'; exit 1",
        }.items():
            tool = tmp / name
            tool.write_text(f"#!/bin/sh\n{body}\n")
            tool.chmod(0o755)
        env = {**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}", "HOME": str(tmp)}
        done = subprocess.run(
            ["bash", str(SCRIPT), *args], env=env, capture_output=True, text=True
        )
        return done, used.exists()


class NotLinux(unittest.TestCase):
    def test_another_system_is_refused_before_sudo(self):
        done, used_sudo = run("Darwin", "--url", "https://example.test/r", "--token", "t")
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertIn("this is Darwin, not Linux", done.stderr)
        self.assertFalse(used_sudo)

    def test_linux_goes_on_to_the_next_check(self):
        done, _ = run("Linux")
        self.assertIn("missing --url", done.stderr)

    def test_help_answers_anywhere(self):
        done, _ = run("Darwin", "--help")
        self.assertEqual(done.returncode, 0, done.stderr)


if __name__ == "__main__":
    unittest.main()
