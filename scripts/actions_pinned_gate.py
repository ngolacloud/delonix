#!/usr/bin/env python3
"""Every third-party GitHub Action is pinned to a 40-hex commit SHA (G-020).

A tag or a branch in `uses:` is mutable: whoever controls the Action can change
what `@v4` points at after review, and the next run of a workflow that already
holds our credentials executes code nobody in this repo has read. A 40-hex SHA
cannot be moved.

This logic used to live INLINE in the `actions-pinned` job of
`.github/workflows/ci.yml`, which meant it could not be run before pushing: the
only way to learn that a new Action was unpinned was to open a pull request and
read the job's log. Now the job calls this script and so does `make gates`, so
one implementation answers both, and the local run and CI cannot drift —
`scripts/ci_coverage_gate.py` is what keeps that true.

Local actions (`uses: ./...`) are this repository's own files and need no pin.

  python3 scripts/actions_pinned_gate.py

stdlib only, like the other Python gates.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github" / "workflows"

# `uses:` as a step key or as the first key of a step's list item, so both
# `      - uses: owner/action@sha` and `        uses: owner/action@sha` match.
_USES = re.compile(r"^\s*(?:-\s*)?uses:\s*(.+?)\s*(?:#.*)?$")
# A pin is 40 hex characters and nothing else after the `@`.
_PINNED = re.compile(r"^[^@\s]+@[0-9a-f]{40}$")


def unpinned() -> list[str]:
    """Return one `file:line: uses: …` line per third-party Action without a pin."""
    bad: list[str] = []
    for wf in sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml")):
        for n, line in enumerate(wf.read_text(encoding="utf-8").splitlines(), 1):
            m = _USES.match(line)
            if not m:
                continue
            ref = m.group(1).strip().strip("\"'")
            if ref.startswith("./"):  # this repo's own composite action
                continue
            if _PINNED.match(ref):
                continue
            rel = wf.relative_to(ROOT).as_posix()
            bad.append(f"{rel}:{n}: uses: {ref}")
    return bad


def main() -> int:
    bad = unpinned()
    if bad:
        print("Third-party Action(s) without a SHA pin (G-020):")
        for line in bad:
            print(f"  {line}")
        print()
        print(
            "Pin each to the 40-hex SHA of the commit you read, keeping the tag as a "
            "trailing comment:\n"
            "  uses: owner/action@11d5960a326750d5838078e36cf38b85af677262 # v4"
        )
        return 1
    print(f"ok — every external Action is pinned to a 40-hex SHA ({len(list(WORKFLOWS.glob('*.yml')))} workflows)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
