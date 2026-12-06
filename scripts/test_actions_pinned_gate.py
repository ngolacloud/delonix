#!/usr/bin/env python3
"""Tests for `scripts/actions_pinned_gate.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

The check used to be inline shell in the `actions-pinned` job, where it could
not be tested at all. These cases pin the two ways a pin gate goes quietly
wrong: accepting something that only LOOKS like a SHA (a 40-hex prefix with a
tag after it, a short SHA), and skipping a line it should have read because the
`uses:` key was written in the other valid position.
"""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SHA = "11d5960a326750d5838078e36cf38b85af677262"


def load(root: Path):
    spec = importlib.util.spec_from_file_location("apg", HERE / "actions_pinned_gate.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.ROOT = root
    mod.WORKFLOWS = root / ".github" / "workflows"
    mod.WORKFLOWS.mkdir(parents=True)
    return mod


class Gate(unittest.TestCase):
    def check(self, body: str) -> list[str]:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        mod = load(root)
        (mod.WORKFLOWS / "w.yml").write_text(body, encoding="utf-8")
        return mod.unpinned()

    def test_a_sha_pinned_action_passes(self):
        self.assertEqual(self.check(f"steps:\n  - uses: owner/act@{SHA} # v4\n"), [])

    def test_a_tag_is_refused_by_the_line_that_carries_it(self):
        bad = self.check("steps:\n  - uses: actions/checkout@v4\n")
        self.assertEqual(len(bad), 1)
        self.assertTrue(bad[0].startswith(".github/workflows/w.yml:2:"), bad)

    def test_a_branch_is_refused(self):
        self.assertEqual(len(self.check("steps:\n  - uses: owner/act@main\n")), 1)

    def test_a_short_sha_is_refused(self):
        self.assertEqual(len(self.check(f"steps:\n  - uses: owner/act@{SHA[:12]}\n")), 1)

    def test_a_sha_with_a_tag_glued_after_it_is_refused(self):
        """`@<40hex>-rc1` is not a pin, and a prefix match would have taken it."""
        self.assertEqual(len(self.check(f"steps:\n  - uses: owner/act@{SHA}-rc1\n")), 1)

    def test_this_repos_own_composite_action_needs_no_pin(self):
        self.assertEqual(self.check("steps:\n  - uses: ./.github/actions/protoc\n"), [])

    def test_uses_as_a_plain_key_is_read_too(self):
        """Both `- uses:` and a bare indented `uses:` are valid YAML for a step."""
        bad = self.check("steps:\n  - name: x\n    uses: owner/act@v1\n")
        self.assertEqual(len(bad), 1, "a `uses:` not starting the list item was skipped")
        self.assertIn(":3:", bad[0])

    def test_a_quoted_ref_is_unwrapped_before_judging(self):
        self.assertEqual(self.check(f'steps:\n  - uses: "owner/act@{SHA}"\n'), [])

    def test_the_real_workflows_of_this_repo_are_all_pinned(self):
        spec = importlib.util.spec_from_file_location("apg_real", HERE / "actions_pinned_gate.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertEqual(mod.unpinned(), [])


if __name__ == "__main__":
    unittest.main(verbosity=0)
