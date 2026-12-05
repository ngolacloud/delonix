#!/usr/bin/env python3
"""The CI workflow runs on EVERY pull request, whatever its base branch.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

THE DEFECT THIS LOCKS. `ci.yml` had:

    pull_request:
      branches: [main, develop]

A pull request whose base is a task branch matched nothing, so GitHub ran no
jobs for it — not one red check, no checks at all. #1187 (ADR-0116) was based on
`feat/regional-topology`, was reviewed, and was merged having never run a single
job; #1185 and #1189 displayed 27 green checks that belonged to a base commit
that no longer existed. A stacked pull request is exactly where CI matters most,
because its base is itself unreviewed.

A filter on `push:` is fine and stays — a push to a task branch is covered by
its pull request, and running both would double every job. The filter that must
never come back is the one on `pull_request:`.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

CI = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"


def trigger_block(name: str) -> str:
    """The indented body of `  <name>:` inside the top-level `on:` mapping."""
    text = CI.read_text(encoding="utf-8")
    m = re.search(r"^on:\s*$", text, re.M)
    assert m, "ci.yml has no top-level `on:` key"
    body = text[m.end() :]
    end = re.search(r"^[^\s#]", body, re.M)
    if end:
        body = body[: end.start()]
    k = re.search(rf"^  {re.escape(name)}:\s*$", body, re.M)
    if not k:
        return ""
    rest = body[k.end() :]
    stop = re.search(r"^  \S", rest, re.M)
    return rest[: stop.start()] if stop else rest


class Triggers(unittest.TestCase):
    def test_the_workflow_runs_on_pull_request(self):
        text = CI.read_text(encoding="utf-8")
        self.assertTrue(
            re.search(r"^  pull_request:\s*$", text, re.M),
            "ci.yml no longer triggers on pull_request",
        )

    def test_pull_request_has_no_branch_filter(self):
        body = trigger_block("pull_request")
        offending = [
            line for line in body.splitlines() if re.match(r"\s*(branches|branches-ignore):", line)
        ]
        self.assertEqual(
            offending,
            [],
            "`pull_request:` carries a branch filter again. A PR based on a task branch "
            "would then match nothing and run NO jobs — the #1187 defect: merged with "
            "zero checks, which reads the same as 'nothing to check'.",
        )

    def test_the_push_filter_is_still_narrow(self):
        """Not a safety property — a guard that nobody widens `push` by accident,
        which would double every job for branches their PR already covers."""
        body = trigger_block("push")
        self.assertIn("branches:", body, "`push:` lost its branch filter")
        self.assertRegex(body, r"branches:\s*\[main,\s*develop\]")


if __name__ == "__main__":
    unittest.main(verbosity=0)
