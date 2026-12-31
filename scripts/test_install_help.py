"""`install.sh --help` is the usage and nothing else (#1772).

It printed every comment of the script, 549 lines, and nothing at all when piped
the way the docs recommend, because `$0` is `bash` there.
"""

import re
import subprocess
import unittest
from pathlib import Path

INSTALL = Path(__file__).resolve().parent / "install.sh"
TEXT = INSTALL.read_text()


def run(args: list[str], **kw) -> str:
    p = subprocess.run(args, capture_output=True, text=True, timeout=30, **kw)
    assert p.returncode == 0, p.stderr
    return p.stdout


class InstallHelp(unittest.TestCase):
    def test_it_fits_on_a_screen_and_is_the_same_when_piped(self):
        direct = run(["bash", str(INSTALL), "--help"])
        piped = run(["bash", "-s", "--", "--help"], input=TEXT)
        self.assertEqual(direct, piped)
        self.assertLess(len(direct.splitlines()), 60)

    def test_it_names_every_flag_the_script_takes(self):
        parser = TEXT[TEXT.index("while [ $# -gt 0 ]; do\n  case") :]
        parser = parser[: parser.index("*) die")]
        flags = set(re.findall(r"^\s+(?:-h\|)?(--[a-z-]+)\)", parser, re.M))
        self.assertGreater(len(flags), 20)
        shown = run(["bash", str(INSTALL), "--help"])
        self.assertEqual([f for f in sorted(flags) if f not in shown], [])


if __name__ == "__main__":
    unittest.main()
