#!/usr/bin/env python3
"""`release_validate_wait.sh`: a suite waits for a quiet bench, says so, and
gives up with the reason after its ceiling (#1037). Stdlib only; the load is a
file the test writes, so no busy host is needed.

Run: python3 scripts/test_release_validate_wait.py
"""
import subprocess
import tempfile
import unittest
from pathlib import Path

WAIT = Path(__file__).resolve().parent / "release_validate_wait.sh"


def run(load: str, max_load: str, ceiling: int, calm_down: bool = False):
    """Runs the wait against a fake loadavg. With `calm_down`, the load drops
    only AFTER the script has said it waits — synchronised on that line, never
    on a sleep: under load `bash` can take longer to start than any fixed delay,
    read the already-lowered file, and never wait (seen once, 2026-12-03)."""
    with tempfile.TemporaryDirectory() as d:
        f = Path(d) / "loadavg"
        f.write_text(f"{load} 1.00 1.00 1/100 1\n")
        script = f'source "{WAIT}"; wait_for_quiet chaos {max_load} {ceiling}'
        env = {"DELONIX_LOADAVG": str(f), "DELONIX_LOADWAIT_STEP": "0.1", "PATH": "/usr/bin:/bin"}
        p = subprocess.Popen(["bash", "-c", script], env=env, text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        first = ""
        if calm_down:
            first = p.stderr.readline()
            f.write_text("0.50 1.00 1.00 1/100 1\n")
        out, err = p.communicate(timeout=30)
        return p.returncode, out, first + err


class WaitForQuiet(unittest.TestCase):
    def test_a_quiet_bench_does_not_wait(self):
        rc, out, err = run("0.80", "4.0", 5)
        self.assertEqual((rc, out, err), (0, "", ""))

    def test_a_busy_bench_that_calms_down_waits_says_so_and_runs(self):
        rc, out, err = run("6.95", "4.0", 20, calm_down=True)
        self.assertEqual(rc, 0)
        self.assertIn("waiting for the bench to go quiet", err)
        self.assertEqual(out, "", "the progress must not be captured with the result")

    def test_a_bench_that_stays_busy_gives_up_with_the_reason(self):
        rc, out, _ = run("6.95", "4.0", 1)
        self.assertEqual(rc, 1)
        self.assertIn("still above 4.0", out)
        self.assertIn("chaos not run", out)


if __name__ == "__main__":
    unittest.main()
