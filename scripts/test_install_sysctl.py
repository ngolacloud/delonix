"""Tests for the sysctl file `install.sh` writes (`/etc/sysctl.d/99-delonix.conf`).

Every re-run of the installer (every upgrade) used to rewrite that file, so a
value an operator tuned there was lost to the next install (2026-12-02
production review). The file now carries a checksum of what the installer
wrote, and a re-run rewrites it only while it is still the installer's.

The block is extracted from `install.sh` itself and run against a temporary
file, so these tests exercise the code the installer runs — no root, no
`/etc`, no `sysctl`.
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

INSTALL = Path(__file__).resolve().parent / "install.sh"
TEXT = INSTALL.read_text()


def sysctl_block() -> str:
    """From `SYSCTL_FILE=` to the write/keep decision, as written in install.sh."""
    m = re.search(
        r"^  SYSCTL_FILE=/etc/sysctl\.d/99-delonix\.conf\n.*?^  fi\n(?=  if \$SUDO sysctl)",
        TEXT,
        re.S | re.M,
    )
    if not m:
        raise AssertionError("the 99-delonix.conf block of install.sh is gone or reshaped")
    return m.group(0)


def run(path: Path) -> str:
    block = sysctl_block().replace("/etc/sysctl.d/99-delonix.conf", str(path), 1)
    script = 'set -euo pipefail\nSUDO=""\nwarn() { echo "WARN: $*"; }\n' + block
    p = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=30)
    if p.returncode != 0:
        raise AssertionError(p.stderr)
    return p.stdout


class SysctlFile(unittest.TestCase):
    def test_a_fresh_file_is_written_with_its_checksum(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "99-delonix.conf"
            self.assertEqual(run(f), "")
            text = f.read_text()
            self.assertIn("# delonix-managed sha256=", text)
            self.assertIn("net.bridge.bridge-nf-call-iptables = 1", text)

    def test_a_re_run_over_its_own_file_rewrites_it(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "99-delonix.conf"
            run(f)
            first = f.read_text()
            self.assertEqual(run(f), "")
            self.assertEqual(f.read_text(), first)

    def test_an_edited_file_is_kept_and_said_so(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "99-delonix.conf"
            run(f)
            edited = f.read_text().replace("vm.max_map_count = 262144", "vm.max_map_count = 524288")
            f.write_text(edited)
            out = run(f)
            self.assertIn("edited by hand", out)
            self.assertEqual(f.read_text(), edited, "the operator's value was overwritten")

    def test_an_old_unmarked_file_with_other_values_is_kept(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "99-delonix.conf"
            f.write_text("# Delonix Runtime\nnet.ipv4.ip_forward = 1\nvm.max_map_count = 1\n")
            out = run(f)
            self.assertIn("edited by hand", out)
            self.assertIn("vm.max_map_count = 1", f.read_text())


if __name__ == "__main__":
    unittest.main()
