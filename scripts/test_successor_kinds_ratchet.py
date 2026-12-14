#!/usr/bin/env python3
"""Unit tests for `successor_kinds_ratchet.py` — stdlib `unittest`, no new
dependency (same reasoning as `test_lang_ratchet.py`).

Two of these exist because the gate's FIRST version was wrong in a way a count
alone could never show, and only a fixture that separates the cases catches it:

* It counted `Sugar` and `Compat` as «has a successor», and flagged seven
  declarations — five of them `kind: Job` and `kind: Dependency` examples that
  are exactly right, because sugar is a shape the writer is MEANT to use.
* `kind: Ingress` in the Helm charts the templates ship is Kubernetes' Kind
  (`networking.k8s.io/v1`), not this engine's. Renaming it would break a chart,
  and a gate that measured the word rather than the document would demand it.

The third keeps the `ALSO_RETIRED` list from outliving its reason.

Run: python3 scripts/test_successor_kinds_ratchet.py
"""
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import successor_kinds_ratchet as g  # noqa: E402

DELONIX = "apiVersion: compute.delonix.io/v1beta1\nkind: {kind}\nmetadata:\n  name: x\n"


class RetiredSpellings(unittest.TestCase):
    def test_sunset_is_read_off_the_table(self):
        """The list is the table's, not a copy kept here."""
        retired = g.retired_spellings()
        for spelling in ("Container", "App", "NetworkZone"):
            self.assertIn(spelling, retired, f"{spelling} is Sunset in the Kind table")

    def test_sugar_and_compat_are_not_retired(self):
        """Sugar is a shape to WRITE; Compat is there for foreign manifests."""
        retired = g.retired_spellings()
        for spelling in ("Job", "Dependency", "Ingress"):
            self.assertNotIn(
                spelling,
                retired,
                f"{spelling} is sugar or compat — a person is meant to write it",
            )

    def test_also_retired_entries_still_need_to_be_here(self):
        """When the table catches up with ADR-0123, the entry must GO, not double up.

        `ALSO_RETIRED` exists only because the table still carries `Application`
        and `Workload` as `Sugar` while an accepted ADR retired them. The day a
        row becomes `Sunset`, `retired_spellings()` finds it on its own and the
        entry here is dead weight that nothing would otherwise notice.
        """
        src = g.KINDS_RS.read_text()
        names = {v: k for k, v in g.CONST.findall(src)}
        for spelling in g.ALSO_RETIRED:
            self.assertIn(spelling, names, f"{spelling} is not a Kind in the table any more")
            const = names[spelling]
            rows = list(g.ROW_KIND.finditer(src))
            for i, m in enumerate(rows):
                if m.group(1) != const:
                    continue
                end = rows[i + 1].start() if i + 1 < len(rows) else len(src)
                form = g.ROW_FORM.search(src, m.end(), end)
                self.assertIsNotNone(form, f"{spelling} has no form in the table")
                self.assertNotIn(
                    form.group(1),
                    g.RETIRING,
                    f"{spelling} is now {form.group(1)} in the table — drop it from "
                    f"ALSO_RETIRED, the table says it on its own",
                )


class Declarations(unittest.TestCase):
    def setUp(self):
        self._root = g.ROOT
        self._tmp = tempfile.TemporaryDirectory()
        g.ROOT = Path(self._tmp.name)
        (g.ROOT / "examples" / "compute").mkdir(parents=True)

    def tearDown(self):
        g.ROOT = self._root
        self._tmp.cleanup()

    def write(self, name: str, text: str):
        (g.ROOT / "examples" / "compute" / name).write_text(text)

    def test_a_delonix_document_declaring_a_sunset_kind_is_found(self):
        self.write("a.yaml", DELONIX.format(kind="Container"))
        hits = g.declarations({"Container": "Sunset"})
        self.assertEqual([(h[0], h[1]) for h in hits], [("examples/compute/a.yaml", "Container")])

    def test_the_kubernetes_kind_of_the_same_name_is_not_counted(self):
        self.write("b.yaml", "apiVersion: networking.k8s.io/v1\nkind: Ingress\n")
        self.assertEqual(g.declarations({"Ingress": "Compat"}), [])

    def test_a_mention_in_a_comment_is_not_a_declaration(self):
        """The sentence that tells a reader what to write instead must survive."""
        self.write(
            "c.yaml",
            "# NOT `kind: NetworkZone` — write `kind: Network` with spec.provider\n"
            + DELONIX.format(kind="Network"),
        )
        self.assertEqual(g.declarations({"NetworkZone": "Sunset"}), [])

    def test_a_second_document_in_the_same_file_is_counted(self):
        self.write("d.yaml", DELONIX.format(kind="Network") + "\n---\n" + DELONIX.format(kind="App"))
        hits = g.declarations({"App": "Sunset"})
        self.assertEqual(len(hits), 1, hits)


class Baseline(unittest.TestCase):
    def test_the_baseline_matches_the_tree(self):
        """A baseline nobody compares is a number that rots."""
        import json

        limit = json.loads(g.BASELINE.read_text())["declarations"]
        self.assertEqual(
            len(g.declarations(g.retired_spellings())),
            limit,
            "the tree and scripts/successor_kinds_baseline.json disagree",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
