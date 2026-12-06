#!/usr/bin/env python3
"""Tests for `scripts/capability_adr_gate.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

Each refusal is proved by injection, and each is asserted on the line that NAMES the
offending pair — a gate that merely turns red tells the next reader nothing about which
ADR to open. The two ways this rule goes quietly wrong are both covered: reading the
status WORD instead of the status TEXT (which is how ADR-0066, `Accepted` and unbuilt in
the same breath, would be missed), and refusing an ADR that declares a capability the
matrix has not proved (noise that gets a gate switched off).
"""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent

MATRIX = """\
# Provider capability matrix

| domain | capability | alpha | beta |
|---|---|---|---|
| network | `net.lb.l4` | supported — check:VirtualIP: it spreads | unsupported-by-provider — a container provider |
|  | `net.lb.health-check` | partial — no live proof yet | not-implemented |
|  | `net.overlay.vxlan` | not-implemented | not-implemented |
"""


def adr(number: str, status: str, caps: str | None) -> str:
    head = f"# ADR-{number}: a thing\n\n- **Status:** {status}\n- **Date:** 2026-01-01\n"
    if caps is not None:
        head += f"- **Capabilities:** {caps}\n"
    return head + "\n## Context\n\nwhy.\n"


def load(root: Path, exceptions: dict[str, str] | None = None):
    spec = importlib.util.spec_from_file_location(
        "cag", HERE / "capability_adr_gate.py"
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.ROOT = root
    mod.ADR_DIR = root / "docs" / "adr"
    mod.MATRIX = root / "docs" / "providers" / "capability-matrix.md"
    mod.EXCEPTIONS = {} if exceptions is None else exceptions
    return mod


class Gate(unittest.TestCase):
    def tree(self, adrs: dict[str, str], matrix: str = MATRIX, exceptions=None):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / "docs" / "adr").mkdir(parents=True)
        (root / "docs" / "providers").mkdir(parents=True)
        (root / "docs" / "providers" / "capability-matrix.md").write_text(matrix, encoding="utf-8")
        for name, body in adrs.items():
            (root / "docs" / "adr" / name).write_text(body, encoding="utf-8")
        return load(root, exceptions)

    def test_the_matrix_is_read_for_supported_cells_only(self):
        mod = self.tree({})
        proved = mod.proved_capabilities()
        self.assertEqual(sorted(proved), ["net.lb.l4"], proved)
        self.assertEqual(proved["net.lb.l4"], ["supported"])

    def test_an_unbuilt_adr_owning_a_proved_capability_is_refused_by_name(self):
        mod = self.tree(
            {"0066-lb.md": adr("0066", "Accepted (2026-10-10). Nothing implemented yet.", "`net.lb.l4`")}
        )
        bad = mod.check()
        self.assertEqual(len(bad), 1, bad)
        self.assertIn("ADR-0066", bad[0])
        self.assertIn("net.lb.l4", bad[0], "the refusal must name the capability")

    def test_the_status_text_is_read_and_not_the_status_word(self):
        """ADR-0066's real shape: `Accepted`, and unbuilt in the same sentence. A rule
        keyed on the word would call this ADR built and stay green."""
        mod = self.tree(
            {"0066-lb.md": adr("0066", "Accepted (2026-10-10). Nothing implemented yet.", "`net.lb.l4`")}
        )
        self.assertEqual(len(mod.check()), 1)

    def test_a_proposed_but_proven_adr_is_not_refused(self):
        """ADR-0084's real shape. «Proposed — implemented, awaiting the owner's GO» is a
        legitimate state here; refusing it would be noise, and noise switches gates off."""
        mod = self.tree(
            {"0084-ov.md": adr("0084", "Proposed (2026-11-02) — PROVEN end-to-end on 2 real VMs.", "`net.lb.l4`")}
        )
        self.assertEqual(mod.check(), [])

    def test_an_unbuilt_adr_whose_capability_is_not_proved_is_not_refused(self):
        mod = self.tree(
            {"0099-x.md": adr("0099", "Proposed — nothing implemented yet.", "`net.overlay.vxlan`")}
        )
        self.assertEqual(mod.check(), [], "the matrix does not prove this one")

    def test_an_adr_that_declares_nothing_is_not_checked(self):
        mod = self.tree({"0070-x.md": adr("0070", "Proposed — nothing implemented yet.", None)})
        self.assertEqual(mod.check(), [])
        self.assertEqual(mod.declarations(), {})

    def test_a_declared_exception_silences_exactly_its_own_pair(self):
        adrs = {
            "0066-lb.md": adr(
                "0066", "Accepted. Nothing implemented yet.", "`net.lb.l4`, `net.lb.health-check`"
            )
        }
        mod = self.tree(adrs, exceptions={"ADR-0066/net.lb.l4": "removed when the owner decides"})
        # `net.lb.health-check` is only `partial` in the fixture, so the exception for
        # `net.lb.l4` is the only one that could fire — and it does not.
        self.assertEqual(mod.check(), [])

    def test_an_exception_for_a_resolved_contradiction_is_itself_refused(self):
        """A note saying «we know» about a contradiction that is gone hides the next one."""
        mod = self.tree(
            {"0066-lb.md": adr("0066", "Accepted. Implemented and exercised.", "`net.lb.l4`")},
            exceptions={"ADR-0066/net.lb.l4": "stale"},
        )
        dead = mod.stale_exceptions()
        self.assertEqual(len(dead), 1, dead)
        self.assertIn("no longer says it is unimplemented", dead[0])

    def test_an_exception_naming_an_adr_that_declares_nothing_is_refused(self):
        mod = self.tree(
            {"0066-lb.md": adr("0066", "Accepted. Nothing implemented yet.", None)},
            exceptions={"ADR-0066/net.lb.l4": "stale"},
        )
        dead = mod.stale_exceptions()
        self.assertEqual(len(dead), 1, dead)
        self.assertIn("no longer declares any capability", dead[0])

    def test_portuguese_is_read_too(self):
        """Several ADRs in this tree have a pt-AO twin; the phrase list covers both."""
        mod = self.tree(
            {"0066-lb.md": adr("0066", "Aceite — nada implementado ainda.", "`net.lb.l4`")}
        )
        self.assertEqual(len(mod.check()), 1)

    def test_the_real_tree_passes(self):
        spec = importlib.util.spec_from_file_location("cag_real", HERE / "capability_adr_gate.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertEqual(mod.check(), [], "a real contradiction is undeclared")
        self.assertEqual(mod.stale_exceptions(), [], "a declared exception has gone stale")

    def test_the_real_tree_still_has_the_adr_0066_contradiction_declared(self):
        """The exception is load-bearing: if ADR-0066 ever stops saying «nothing
        implemented yet», `stale_exceptions` above turns red and this one documents why."""
        spec = importlib.util.spec_from_file_location("cag_real2", HERE / "capability_adr_gate.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertIn("ADR-0066/net.lb.l4", mod.EXCEPTIONS)
        self.assertIn("net.lb.l4", mod.proved_capabilities(), "the matrix stopped proving it")


if __name__ == "__main__":
    unittest.main(verbosity=0)
