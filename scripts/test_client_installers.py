#!/usr/bin/env python3
"""The macOS and Windows clients are published whole, and their installers agree.

What each installer DOES is proved on its own system by client_install_check.py. This
is what can be checked anywhere: that the names, the key and the lists match.
"""

import re
import unittest
from pathlib import Path

import verify_release_assets as vra

ROOT = Path(__file__).resolve().parent.parent
SH = (ROOT / "scripts/install.sh").read_text(encoding="utf-8")
PS1_BYTES = (ROOT / "scripts/install.ps1").read_bytes()
PS1 = PS1_BYTES.decode("utf-8")
RELEASE = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
CI = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
CLIENTS = {
    "delonix-aarch64-macos",
    "delonix-x86_64-windows.exe",
    "delonix-aarch64-windows.exe",
}
SUMS_LINE = next(l for l in RELEASE.splitlines() if "sha256sum delonix-" in l and "> SHA256SUMS" in l)


class ClientInstallers(unittest.TestCase):
    def test_both_installers_trust_the_same_key(self):
        self.assertIn(f"$publicKey = '{vra.read_pubkey_from_install()}'", PS1)
        # `delonix system upgrade` verifies with a copy of its own.
        rs = (ROOT / "crates/adapters/delonix-release/src/release.rs").read_text()
        self.assertIn(f'PUBLIC_KEY: &str = "{vra.read_pubkey_from_install()}"', rs)

    def test_the_installers_ask_for_the_names_the_release_publishes(self):
        asked = set(re.findall(r'^MACOS_ASSET="([^"]+)"', SH, re.M))
        asked |= set(re.findall(r"\$asset = '([^']+)'", PS1))
        self.assertEqual(asked, CLIENTS)

    def test_ci_and_the_release_build_the_same_clients(self):
        for name, text in (("ci.yml", CI), ("release.yml", RELEASE)):
            built = set(re.findall(r"asset: (delonix-[\w.-]+)", text))
            self.assertEqual(built, CLIENTS, name)

    def test_the_release_waits_for_the_clients(self):
        self.assertRegex(RELEASE, r"needs: \[build-arm64, build-host-client\]")

    def test_clients_and_installer_are_inside_the_signed_manifest(self):
        for name in CLIENTS | {"install.ps1"}:
            self.assertIn(f" {name} ", SUMS_LINE)

    def test_every_signed_file_has_provenance_or_is_named_as_having_none(self):
        # The check after publishing fails on a listed file that is in neither.
        # install-dev.sh was in neither, and v0.3.0 would have found out by failing.
        subjects = set(re.findall(r"^ +dist-release/(\S+)$", RELEASE, re.M))
        listed = set(SUMS_LINE.split("sha256sum", 1)[1].split(">")[0].split())
        self.assertEqual(listed - subjects - vra.NOT_PROVENANCE_SUBJECTS, set())

    def test_the_powershell_installer_is_ascii(self):
        self.assertTrue(PS1_BYTES.isascii())

    def test_the_powershell_installer_never_closes_the_users_window(self):
        code = "\n".join(l for l in PS1.splitlines() if not l.lstrip().startswith("#"))
        self.assertNotRegex(code, r"(?im)^\s*exit\b|[;{]\s*exit\b")


if __name__ == "__main__":
    unittest.main()
