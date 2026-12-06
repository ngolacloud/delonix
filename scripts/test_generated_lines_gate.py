#!/usr/bin/env python3
"""Unit tests for `scripts/generated_lines_gate.py` — stdlib `unittest`, no new
dependency (same reasoning as `test_arch_fitness.py`).

The gate itself walks the real tree; these pin the decisions, which is where a gate
like this goes wrong. Measured live as well, and worth recording because a ratchet
that cannot fail is the trap this repo keeps meeting: with the committed
one-line `docs/handbook/en/search-index.js` put back, the gate answered
`FAIL longest_generated_line: 540847 (ceiling 4000)`.

Run: python3 scripts/test_generated_lines_gate.py
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generated_lines_gate as g  # noqa: E402


class Ceiling(unittest.TestCase):
    def test_the_ceiling_is_banked_at_the_grain(self):
        self.assertEqual(g.ceiling(3_411), 4_000)
        self.assertEqual(g.ceiling(4_000), 4_000)
        self.assertEqual(g.ceiling(4_001), 5_000)

    def test_the_committed_baseline_is_on_the_grid(self):
        """A conflict here resolved by typing the measured value would leave a
        ceiling nobody banked, and the gate says so rather than passing."""
        want = json.loads(g.BASELINE.read_text(encoding="utf-8"))["longest_generated_line"]
        self.assertEqual(want % g.GRAIN, 0, f"{want} is off the grid")


class Longest(unittest.TestCase):
    def test_the_longest_line_is_measured_in_bytes_not_characters(self):
        """The handbook is in four languages; `é` and `粒` are 2 and 3 bytes. Git
        and the merge work on bytes, so the measurement has to."""
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "x.html"
            p.write_text("ab\n" + "粒" * 10 + "\n", encoding="utf-8")
            g_root, g.ROOT = g.ROOT, Path(d)
            try:
                self.assertEqual(g.longest("x.html"), (30, 2))
            finally:
                g.ROOT = g_root

    def test_the_trailing_newline_is_not_counted(self):
        with tempfile.TemporaryDirectory() as d:
            (Path(d) / "x.json").write_text("abcd\n", encoding="utf-8")
            g_root, g.ROOT = g.ROOT, Path(d)
            try:
                self.assertEqual(g.longest("x.json"), (4, 1))
            finally:
                g.ROOT = g_root


class Coverage(unittest.TestCase):
    def test_every_pattern_still_matches_a_tracked_file(self):
        """A gate whose glob stopped matching passes while guarding nothing — the
        failure this repo has already had twice. So each pattern is asked on its own,
        never only the union."""
        for pattern in g.COVERED:
            out = subprocess.run(
                ["git", "ls-files", "-z", pattern], cwd=g.ROOT,
                capture_output=True, text=True, check=True,
            )
            self.assertTrue(
                [p for p in out.stdout.split("\0") if p],
                f"{pattern} matches no tracked file — the gate stopped guarding it",
            )

    def test_the_known_offenders_are_covered(self):
        """The five files the conflicts were actually measured on. If a rename takes
        one out of the globs, this fails instead of going quietly green."""
        files = set(g.tracked())
        for path in (
            "docs/codigos.html",
            "docs/kinds.html",
            "docs/search-index.json",
            "docs/handbook/en/search-index.js",
            "docs/handbook/pt-AO/search-index.js",
        ):
            self.assertIn(path, files)

    def test_a_pattern_has_a_reason_written_down(self):
        for pattern, why in g.COVERED.items():
            self.assertTrue(why.strip(), f"{pattern} has no reason")


if __name__ == "__main__":
    unittest.main()
