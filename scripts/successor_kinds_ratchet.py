#!/usr/bin/env python3
"""Documentation names the successor: no example may DECLARE a retired Kind.

# What this closes

The owner's rule, 2026-12-13: documentation, examples and templates name only
the Kind a reader should write — the successor, never the spelling it replaced.

The rule needs a definition sharp enough to gate, because the obvious one is
wrong. A plain count of a retired spelling across `docs/` and `examples/`
measured **208 occurrences in 73 files**, and reading all of them showed the
count is almost entirely made of text that MUST stay:

  * 80 in 19 files are GENERATED (`docs/*.html`, the search indexes): they track
    `docs/gen.py` and the Kind table, and are never edited by hand.
  * 79 in 28 files are the dated record (`docs/releases/`, `docs/RELEASES.md`)
    and the GENERATED JSON schema, which has to keep listing every spelling the
    engine still LOADS.
  * 30 in 10 files are Kubernetes' own `kind: Ingress` in the Helm charts the
    templates ship (`networking.k8s.io/v1`) — a different Kind that happens to
    share a word. Rewriting those breaks the charts.
  * Of the 19 that are left, every single one is a CONTRAST or a MIGRATION note
    — «NOT `kind: NetworkZone` — it is `kind: Network` with `spec.provider`»,
    «Not a `kind: Container`: no exec, logs or exit status». Deleting those does
    not apply the rule, it deletes the only sentence that tells a reader holding
    an old manifest what to write instead.

So the gated rule is narrower than the sentence that motivated it, and it is the
part that can actually mislead: **a document may not DECLARE a retired Kind.**
A `kind:` field in a delonix document is what a reader copies; a backtick inside
a comment is what a reader is warned by.

# Where the list of retired Kinds comes from

From the Kind table itself (`crates/contexts/delonix-stack/src/domain/kinds.rs`),
parsed here, never copied. A second list would be the defect that module's own
header exists to describe: «six lists that had to agree and drifted». A Kind
that gains a successor tomorrow is covered by this gate the same day, with no
edit here.

    python3 scripts/successor_kinds_ratchet.py          # checks
    python3 scripts/successor_kinds_ratchet.py --list    # shows each declaration
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
KINDS_RS = ROOT / "crates" / "contexts" / "delonix-stack" / "src" / "domain" / "kinds.rs"
BASELINE = Path(__file__).resolve().parent / "successor_kinds_baseline.json"

# The documents a reader copies from. Deliberately NOT `docs/**/*.html` (generated),
# `docs/schema/` (generated from the code, and has to keep loading every spelling)
# or `docs/releases/` (the dated record — the same exclusion `docs_cli_gate` makes,
# for the same reason).
TARGETS = (
    "examples/**/*.yaml",
    "examples/**/*.yml",
    "docs/**/*.yaml",
    "docs/**/*.yml",
    "images/**/*.yaml",
    "bins/delonix/templates/**/*.yaml",
    "bins/delonix/templates/**/*.yml",
)
EXCLUDE = ("docs/releases/", "docs/schema/")

CONST = re.compile(r'^pub const ([A-Z_0-9]+): &str = "([^"]+)";', re.M)
# A row of the table: the `kind:` naming a const, then the first `form:` after it.
ROW_KIND = re.compile(r"^\s*kind: ([A-Z_0-9]+),\s*$", re.M)
ROW_FORM = re.compile(r"^\s*form: Form::(\w+)", re.M)
# A YAML document's own fields, at column 0 and not inside a comment.
DECL_KIND = re.compile(r"^kind:\s*([A-Za-z][A-Za-z0-9]*)\s*$", re.M)
DECL_API = re.compile(r"^apiVersion:\s*(\S+)\s*$", re.M)
# The ONE form that means «announced, on its way out»: a `Sunset` row still
# applies, and is no longer the way to write it.
#
# `Sugar` and `Compat` are deliberately NOT here, and the first version of this
# gate had them, which is how the distinction got measured. A `Sugar` Kind is a
# convenience the writer is MEANT to use — the table says so of `Dependency`
# («both are things a person writes inside a Stack») and `Job` is sugar for a
# `Pod` that runs to completion. Counting them flagged seven declarations, five
# of them `Job`/`Dependency` examples that are exactly right. A `Compat` Kind is
# a foreign schema accepted verbatim; it exists FOR the reader arriving with
# Kubernetes manifests, so its example page is the point of it.
RETIRING = {"Sunset"}

# What an ACCEPTED decision retired while the table still carries another form.
# ADR-0123 (accepted 2026-12-10) decides that `Application` and `Workload` stop
# being written and convert to `Pod`; the table still has both as `Sugar`
# because its six slices are unbuilt. The authority for «which Kind do I write»
# is the accepted decision, so they are counted here until the table catches up
# and `test_successor_kinds_ratchet.py` says this entry can go.
ALSO_RETIRED = {"Application": "ADR-0123", "Workload": "ADR-0123"}


def retired_spellings() -> dict[str, str]:
    """`{spelling: form}` for every Kind the table no longer wants written."""
    src = KINDS_RS.read_text()
    names = dict(CONST.findall(src))
    if not names:
        sys.exit(f"{KINDS_RS}: no `pub const NAME: &str = \"...\"` found — did the table move?")
    out: dict[str, str] = {}
    rows = list(ROW_KIND.finditer(src))
    for i, m in enumerate(rows):
        end = rows[i + 1].start() if i + 1 < len(rows) else len(src)
        form = ROW_FORM.search(src, m.end(), end)
        if not form or form.group(1) not in RETIRING:
            continue
        spelling = names.get(m.group(1))
        if spelling:
            out[spelling] = form.group(1)
    for spelling, why in ALSO_RETIRED.items():
        out.setdefault(spelling, why)
    if not out:
        sys.exit(f"{KINDS_RS}: no retiring row found — this gate stopped guarding anything")
    return out


def declarations(retired: dict[str, str]) -> list[tuple[str, str, str]]:
    """`(path, kind, apiVersion)` for every delonix document declaring a retired Kind.

    The `apiVersion` test is what keeps Kubernetes' `kind: Ingress` in the Helm
    charts out of the count: same word, different Kind, and renaming it would
    break the chart it ships in.
    """
    hits: list[tuple[str, str, str]] = []
    seen: set[Path] = set()
    for pattern in TARGETS:
        for p in sorted(ROOT.glob(pattern)):
            rel = p.relative_to(ROOT).as_posix()
            if p in seen or not p.is_file() or rel.startswith(EXCLUDE):
                continue
            seen.add(p)
            for doc in p.read_text(errors="ignore").split("\n---"):
                k = DECL_KIND.search(doc)
                if not k or k.group(1) not in retired:
                    continue
                api = DECL_API.search(doc)
                version = api.group(1) if api else "(no apiVersion)"
                if "delonix.io/" not in version:
                    continue
                hits.append((rel, k.group(1), version))
    return hits


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--list", action="store_true", help="show each declaration")
    args = ap.parse_args()

    retired = retired_spellings()
    hits = declarations(retired)
    limit = json.loads(BASELINE.read_text())["declarations"]

    if args.list:
        for rel, kind, version in hits:
            print(f"{rel}: kind: {kind} ({retired[kind]})  apiVersion: {version}")
        print(f"{len(hits)} declaration(s); baseline {limit}")
        return 0

    retired_list = ", ".join(f"{k} ({v})" for k, v in sorted(retired.items()))
    if len(hits) > limit:
        print(f"FAIL  successor kinds: {len(hits)} declaration(s) > {limit} — a document "
              f"declares a Kind that has a successor.")
        for rel, kind, version in hits:
            print(f"      - {rel}: kind: {kind} ({retired[kind]})")
        print("      Write the successor the Kind table names, or lower the count.")
        print("      `--list` shows them all; the retired spellings are: " + retired_list)
        return 1
    if len(hits) < limit:
        print(f"FAIL  successor kinds: {len(hits)} declaration(s) < baseline {limit} — the "
              f"count went DOWN and the baseline did not.")
        print(f"      Set \"declarations\" to {len(hits)} in {BASELINE.name}, in the same "
              f"commit, so the gate keeps guarding the new floor.")
        return 1
    print(f"ok    successor kinds: {len(hits)} declaration(s), at the baseline; "
          f"{len(retired)} retired spelling(s) read off the Kind table")
    return 0


if __name__ == "__main__":
    sys.exit(main())
