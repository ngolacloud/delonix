#!/usr/bin/env python3
"""Whoever knows WHERE the node record lives does not also decide HOW it is encoded.

The node record (`<root>/node/node.json`, ADR-0101 A6) has two writers by design: the
declarative `kind: Node` apply in `bins/delonix`, and the `SetNode*` RPCs in
`delonix-node-api`. Two writers of one file is a standing invitation to drift, and this
file has drifted twice already:

  * ADR-0115 §3 — each writer had its own label merge, and `SetNodeLabels` wiped the
    `delonix.io/*` bookkeeping that the declarative writer preserved. The fix was to move
    `replace_user_labels` into `delonix-model` so there was one rule.
  * 2026-12-05 — each writer still had its own JSON and its own damaged-record error, and
    they said different things. The node API named the path and the way out; the CLI said
    `node record is damaged (…)` and named neither, which also made it the only one of
    the five "is damaged" messages in `bins/delonix/src/cmd` that broke the house form.
    Nobody changed a rule. The second copy just never caught up with the first.

Both fixes have the same shape, so this gate keeps that shape: the judgement lives in
`delonix-model::node_meta` and each writer is left with the syscall. Concretely — a file
that names `node_meta::record_path` must not also name a `serde_json` encode or decode.
Knowing the path and owning the bytes in the same file IS the second copy, whatever it is
called next time.

The rule is narrow on purpose. It says nothing about `serde_json` anywhere else, and
nothing about the many unrelated `record_path` helpers in this tree (there are a dozen,
for images, routes, gitops sources and more) — only about the node record's one.

  python3 scripts/node_record_one_writer_gate.py

stdlib only, like the other Python gates.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Where the judgement is allowed to live: the foundation module that owns the type.
OWNER = "crates/foundation/delonix-model/src/node_meta.rs"

# The node record's path helper, named through its module so the dozen unrelated
# `record_path` helpers in this tree are not swept up.
PATH_CALL = re.compile(r"\bnode_meta::record_path\b")
# Encoding or decoding the record. `to_vec_pretty`/`to_vec`/`to_string` write it,
# `from_slice`/`from_str`/`from_reader` read it.
CODEC = re.compile(
    r"\bserde_json::(?:to_vec_pretty|to_vec|to_string_pretty|to_string"
    r"|from_slice|from_str|from_reader)\b"
)


def offenders() -> list[str]:
    """One `file:line: …` per file that knows the path and also owns the bytes."""
    bad: list[str] = []
    for src in sorted(ROOT.rglob("*.rs")):
        rel = src.relative_to(ROOT).as_posix()
        if rel.startswith("target/") or "/target/" in rel or rel == OWNER:
            continue
        text = src.read_text(encoding="utf-8", errors="replace")
        if not PATH_CALL.search(text):
            continue
        for n, line in enumerate(text.splitlines(), 1):
            if CODEC.search(line):
                bad.append(f"{rel}:{n}: {line.strip()}")
    return bad


def main() -> int:
    bad = offenders()
    if bad:
        print("A second encoder of the node record (one writer, ADR-0101 A6 / ADR-0115 §3):")
        for line in bad:
            print(f"  {line}")
        print()
        print(
            "This file names `node_meta::record_path`, so it is a writer of the node\n"
            "record — and it encodes or decodes the JSON itself, which is the second copy\n"
            "that drifted twice before. Call `delonix_model::node_meta::encode` and\n"
            "`decode_read` instead: they own the bytes, what an absent file means, and what\n"
            "a damaged one says. Keep the syscall; give up the judgement."
        )
        return 1
    print("ok — the node record has one encoder; its writers hold only the syscall")
    return 0


if __name__ == "__main__":
    sys.exit(main())
