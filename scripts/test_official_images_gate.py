#!/usr/bin/env python3
"""Unit tests for `scripts/official_images_gate.py` — stdlib `unittest`, no new
dependency and NO NETWORK (dev tooling, like the other `test_*.py` here).

The gate itself has to reach a registry; what is tested here is everything
around that reach, because that is where a gate goes wrong without saying so:

  * it reads the `OFFICIAL_*` constants out of the real tree — a gate that
    found none would check nothing and must FAIL, not pass;
  * it derives the owner from those constants, so pointing the code at another
    owner moves the gate with it and never leaves it asking about the old one;
  * a registry that answers "not served" and a network that could not be
    reached are DIFFERENT outcomes. #1041 is the second time a name in this
    area was wrong without failing anything, so a gate that lets a dropped
    connection read as green would be the third.

Run: python3 scripts/test_official_images_gate.py
"""
import sys
import unittest
import urllib.error
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import official_images_gate as g  # noqa: E402


class ReadsTheTree(unittest.TestCase):
    def test_the_constants_are_found_in_the_real_tree(self):
        found = g.constants()
        self.assertTrue(found, "no OFFICIAL_* constant found in bins/ or crates/")
        names = {n for n, _ in found}
        self.assertIn("OFFICIAL_VM_BASE_IMAGE", names)
        for _, ref in found:
            self.assertIn("/", ref, f"{ref} is not a registry reference")

    def test_finding_nothing_is_a_failure_and_not_a_pass(self):
        """A renamed constant must break the gate loudly: a gate that checks
        zero images is not a gate that found zero problems."""
        real = g.constants
        g.constants = lambda: []
        try:
            self.assertEqual(g.main(), 1)
        finally:
            g.constants = real


class OwnerComesFromTheCode(unittest.TestCase):
    def test_the_owner_is_read_from_the_constants(self):
        self.assertEqual(
            g.owners([("A", "ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04")]),
            [("ghcr.io", "ngolacloud")],
        )

    def test_a_moved_owner_moves_the_gate(self):
        """Repointing the constants must not leave the gate asking about the
        owner that was abandoned — that is how it would stay green on a name
        nobody uses."""
        self.assertEqual(
            g.owners([("A", "ghcr.io/angolardevops/delonix-vm-k8s:1.36")]),
            [("ghcr.io", "angolardevops")],
        )

    def test_each_owner_once_and_in_the_order_seen(self):
        refs = [
            ("A", "ghcr.io/one/delonix-vm-base:t"),
            ("B", "ghcr.io/two/delonix-vm-k8s:t"),
            ("C", "ghcr.io/one/delonix-vm-appliances:t"),
        ]
        self.assertEqual(
            g.owners(refs), [("ghcr.io", "one"), ("ghcr.io", "two")]
        )


class SplitsAReference(unittest.TestCase):
    def test_a_tag_is_separated_from_the_repository(self):
        self.assertEqual(
            g.split("ghcr.io/o/delonix-vm-base:ubuntu-24.04"),
            ("ghcr.io", "o/delonix-vm-base", "ubuntu-24.04"),
        )

    def test_no_tag_means_the_repository_itself_is_the_question(self):
        """`None` for the tag, so the caller asks the TAG LIST. Inventing
        `:latest` would 404 on a repository that is served perfectly well —
        none of the curated ones publishes a `latest`."""
        self.assertEqual(
            g.split("ghcr.io/o/delonix-vm-appliances"),
            ("ghcr.io", "o/delonix-vm-appliances", None),
        )

    def test_the_curated_repositories_are_all_three(self):
        """base and k8s come from the constants; appliances is named in NO
        constant at all, and it is the third of the three #1041 measured."""
        self.assertEqual(
            set(g.CURATED_REPOS),
            {"delonix-vm-base", "delonix-vm-k8s", "delonix-vm-appliances"},
        )


class ThreeAnswersNotTwo(unittest.TestCase):
    """`ask` must map a registry's refusal and an unreachable registry to
    different states. The gate's exit code depends on the difference: a FAIL is
    the issue, an UNKNOWN is a gate that did not run."""

    def _with_urlopen(self, fake):
        real = g.urllib.request.urlopen
        g.urllib.request.urlopen = fake
        self.addCleanup(lambda: setattr(g.urllib.request, "urlopen", real))

    def test_a_403_is_a_failure(self):
        def fake(req, timeout=0):
            raise urllib.error.HTTPError(
                "u", 403, "Forbidden", None, None
            )

        self._with_urlopen(fake)
        state, why = g.ask("https://x/y", None, "HEAD")
        self.assertEqual(state, g.NO)
        self.assertIn("403", why)

    def test_an_unreachable_registry_is_not_a_failure(self):
        def fake(req, timeout=0):
            raise urllib.error.URLError("no route")

        self._with_urlopen(fake)
        state, why = g.ask("https://x/y", None, "HEAD")
        self.assertEqual(state, g.UNKNOWN)
        self.assertNotEqual(state, g.NO)

    def test_a_200_resolves(self):
        class R:
            status = 200

            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

        self._with_urlopen(lambda req, timeout=0: R())
        self.assertEqual(g.ask("https://x/y", None, "HEAD")[0], g.OK)

    def test_only_a_failure_makes_the_gate_red_as_the_issue(self):
        """Exit 1 is "the images are not there"; exit 2 is "the gate could not
        ask". They must not collapse: a flaky network reporting exit 1 would
        send a reader to republish packages that are already fine."""
        real = g.constants
        g.constants = lambda: [("OFFICIAL_X", "ghcr.io/o/delonix-vm-base:t")]
        self.addCleanup(lambda: setattr(g, "constants", real))

        g.resolve_tag = lambda ref: (g.UNKNOWN, "network")
        g.resolve_repo = lambda reg, repo: (g.UNKNOWN, "network")
        self.assertEqual(g.main(), 2)

        g.resolve_tag = lambda ref: (g.NO, "HTTP 403")
        g.resolve_repo = lambda reg, repo: (g.NO, "HTTP 403")
        self.assertEqual(g.main(), 1)

        g.resolve_tag = lambda ref: (g.OK, "HTTP 200")
        g.resolve_repo = lambda reg, repo: (g.OK, "HTTP 200")
        self.assertEqual(g.main(), 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
