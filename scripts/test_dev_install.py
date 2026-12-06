#!/usr/bin/env python3
"""Unit tests for `scripts/dev-install.sh` — stdlib `unittest`, no new
dependency (same reasoning as `test_install_editor.py`, which also tests shell
by extracting it); discovered by the CI `script-tests` job.

What they pin: which binaries `make install` installs on each platform, and
that the macOS client is never asked to generate completions or man pages.

The second one is not cosmetic. On macOS the installed `delonix` is the host
client (ADR-0036): it owns `machine ...` and FORWARDS everything else into the
Linux guest. So `"$cli" completion shell bash` there does not ask the client —
it asks the guest's engine, and would install the ENGINE's completions under
the client's name, describing a CLI that binary does not have.

Run: python3 scripts/test_dev_install.py
"""
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "dev-install.sh"


def binaries_block() -> str:
    """The `BINARIES=` assignment and the platform override right after it.

    Extracted from the script itself rather than restated, so the test cannot
    pass against a copy of the rule that has since drifted.
    """
    text = SCRIPT.read_text()
    m = re.search(r"^BINARIES=\(.*?^fi$", text, re.M | re.S)
    if not m:
        raise AssertionError(
            "no `BINARIES=(...)` block followed by a platform `fi` in dev-install.sh — "
            "if the platform override moved, this test has to follow it"
        )
    return m.group(0)


def binaries_for(system: str) -> list:
    """Run the extracted block with `uname` stubbed to `system`."""
    with tempfile.TemporaryDirectory() as tmp:
        stub = Path(tmp) / "uname"
        stub.write_text(f'#!/bin/sh\necho "{system}"\n')
        stub.chmod(0o755)
        out = subprocess.run(
            ["bash", "-c", f'PATH="{tmp}:$PATH"\n{binaries_block()}\nprintf "%s\\n" "${{BINARIES[*]}}"'],
            capture_output=True, text=True, check=True,
        )
        return out.stdout.split()


class WhichBinariesAreInstalled(unittest.TestCase):
    def test_linux_installs_the_engine(self):
        self.assertEqual(
            binaries_for("Linux"),
            ["delonix", "delonix-cri", "delonix-mgmt", "delonix-mcp", "delonix-node-api"],
        )

    def test_macos_installs_the_host_client_under_the_name_delonix(self):
        # The engine's crates do not link on macOS at all, so asking for
        # `delonix-cri` there fails a `make install` that followed a `make build`
        # which had just succeeded — measured, and the reason this exists.
        self.assertEqual(binaries_for("Darwin"), ["delonix", "delonix-machine"])

    def test_macos_installs_no_engine_binary(self):
        for b in ("delonix-cri", "delonix-mgmt", "delonix-mcp", "delonix-node-api"):
            self.assertNotIn(b, binaries_for("Darwin"))

    def test_the_command_people_type_is_installed_on_both(self):
        for system in ("Linux", "Darwin"):
            self.assertIn("delonix", binaries_for(system),
                          f"`delonix` itself must be installed on {system}")


class GeneratedFilesAreNotAskedOfTheClient(unittest.TestCase):
    def setUp(self):
        text = SCRIPT.read_text()
        m = re.search(r"^install_generated\(\) \{.*?^\}$", text, re.M | re.S)
        self.assertIsNotNone(m, "install_generated() not found in dev-install.sh")
        self.body = m.group(0)

    def test_it_returns_early_on_macos(self):
        self.assertRegex(self.body, r'uname -s.*?=\s*Darwin', )
        self.assertIn("return 0", self.body)

    def test_the_guard_comes_before_the_first_use_of_the_cli(self):
        # Order is the whole property: a guard placed after the first
        # `"$cli" completion` would already have asked the guest.
        guard = self.body.find("Darwin")
        first_use = self.body.find('"$cli"')
        self.assertNotEqual(first_use, -1, "install_generated no longer invokes $cli")
        # `find` returns -1 when absent, and -1 is less than any index: without
        # this the comparison below passes on a body with NO guard at all.
        # Verified — the first version of this test passed against the defect.
        self.assertNotEqual(guard, -1, "install_generated has no macOS guard")
        self.assertLess(
            guard, first_use,
            "the macOS guard must precede every $cli invocation, or the client is "
            "asked for completions and forwards the question into the guest",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
