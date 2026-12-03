#!/usr/bin/env python3
"""The CI of a commit on `main` is never cancelled by a later one (#1069).

The release gate refuses a tag whose commit has a `cancelled` check-run, so a
concurrency group shared by every commit of `main` turned a routine merge into
a release that could not be published. Stdlib only, the workflow read as text,
like the repo's other workflow gates (`test_tmp_roots_gate.py`).

Run: python3 scripts/test_ci_concurrency.py
"""
import re
import unittest
from pathlib import Path

CI = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"


def concurrency_group(workflow: str) -> str:
    """The `group:` of the workflow's TOP-LEVEL `concurrency:` block."""
    m = re.search(r"^concurrency:\n(?:[ \t]+.*\n)*?[ \t]+group:[ \t]*(.+)$", workflow, re.M)
    if not m:
        raise AssertionError("ci.yml has no top-level concurrency group")
    return m.group(1).strip()


def main_runs_are_per_commit(group: str) -> bool:
    """A group that, on `main`, is the commit — so no later commit shares it."""
    return "refs/heads/main" in group and "github.sha" in group


class CiConcurrency(unittest.TestCase):
    def test_main_commits_get_a_group_of_their_own(self):
        group = concurrency_group(CI.read_text(encoding="utf-8"))
        self.assertTrue(main_runs_are_per_commit(group), f"group: {group}")

    def test_the_old_per_ref_group_is_caught(self):
        old = "concurrency:\n  group: ci-${{ github.ref }}\n  cancel-in-progress: true\n"
        self.assertFalse(main_runs_are_per_commit(concurrency_group(old)))


if __name__ == "__main__":
    unittest.main()
