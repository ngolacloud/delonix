#!/usr/bin/env python3
"""Tests for `scripts/node_record_one_writer_gate.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

The two ways a rule like this goes wrong are both covered: sweeping up one of the dozen
unrelated `record_path` helpers in this tree (a false refusal nobody can act on), and
missing a second encoder because it was spelled with a different `serde_json` call.
"""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent

WRITER_WITH_CODEC = """\
use delonix_model::node_meta;
fn load() -> Result<NodeRecord> {
    let bytes = std::fs::read(node_meta::record_path(&root()))?;
    serde_json::from_slice(&bytes).map_err(|e| Error::Invalid(format!("damaged ({e})")))
}
"""

WRITER_WITHOUT_CODEC = """\
use delonix_model::node_meta;
fn load() -> Result<NodeRecord> {
    let p = node_meta::record_path(&root());
    node_meta::decode_read(std::fs::read(&p), &p)
}
"""

# One of the many unrelated helpers: an image record, not the node record.
UNRELATED_RECORD_PATH = """\
fn record_path(&self, id: &str) -> PathBuf {
    self.dir.join(format!("{id}.json"))
}
fn load(&self, id: &str) -> Option<Image> {
    serde_json::from_slice(&std::fs::read(self.record_path(id)).ok()?).ok()
}
"""


def load(root: Path):
    spec = importlib.util.spec_from_file_location(
        "nrg", HERE / "node_record_one_writer_gate.py"
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.ROOT = root
    return mod


class Gate(unittest.TestCase):
    def check(self, files: dict[str, str]) -> list[str]:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        for rel, body in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(body, encoding="utf-8")
        return load(root).offenders()

    def test_a_writer_that_also_encodes_is_refused_by_the_line_that_does_it(self):
        bad = self.check({"bins/delonix/src/cmd/node.rs": WRITER_WITH_CODEC})
        self.assertEqual(len(bad), 1, bad)
        self.assertTrue(bad[0].startswith("bins/delonix/src/cmd/node.rs:4:"), bad)
        self.assertIn("from_slice", bad[0], "the refusal must name the offending call")

    def test_a_writer_that_only_holds_the_syscall_passes(self):
        self.assertEqual(self.check({"bins/delonix/src/cmd/node.rs": WRITER_WITHOUT_CODEC}), [])

    def test_an_unrelated_record_path_helper_is_not_swept_up(self):
        """There are a dozen `record_path` helpers in this tree — images, routes, gitops
        sources. Only the node record's, named through its module, is this gate's business;
        a gate that refuses the others is one nobody can act on."""
        self.assertEqual(self.check({"crates/adapters/delonix-oci/src/image.rs": UNRELATED_RECORD_PATH}), [])

    def test_every_spelling_of_the_codec_is_caught(self):
        for call in (
            "serde_json::to_vec_pretty(r)",
            "serde_json::to_vec(r)",
            "serde_json::to_string(r)",
            "serde_json::to_string_pretty(r)",
            "serde_json::from_slice(&b)",
            "serde_json::from_str(&s)",
            "serde_json::from_reader(f)",
        ):
            body = f"use delonix_model::node_meta;\nfn f() {{ node_meta::record_path(r); let _ = {call}; }}\n"
            with self.subTest(call=call):
                self.assertEqual(
                    len(self.check({"bins/delonix/src/cmd/node.rs": body})), 1, call
                )

    def test_the_owner_module_itself_is_exempt(self):
        """`delonix-model::node_meta` is where the bytes are SUPPOSED to live."""
        body = "pub fn encode(r: &NodeRecord) -> Result<Vec<u8>> { serde_json::to_vec_pretty(r) }\n\
pub fn record_path(root: &Path) -> PathBuf { root.join(\"node\").join(\"node.json\") }\n\
fn x() { node_meta::record_path(r); }\n"
        self.assertEqual(
            self.check({"crates/foundation/delonix-model/src/node_meta.rs": body}), []
        )

    def test_the_real_tree_passes(self):
        spec = importlib.util.spec_from_file_location(
            "nrg_real", HERE / "node_record_one_writer_gate.py"
        )
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertEqual(mod.offenders(), [])


if __name__ == "__main__":
    unittest.main(verbosity=0)
