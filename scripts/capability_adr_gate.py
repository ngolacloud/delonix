#!/usr/bin/env python3
"""An ADR that says nothing is implemented cannot own a `supported` capability.

WHY. On 2026-12-05 the regional phase was planned against a baseline that was wrong by
two whole features, because the ADRs and the capability matrix disagreed and the ADRs
were believed. Measured, and still true in this tree:

  * ADR-0066 (L4 load balancer) reads "Nothing implemented yet", while
    `net.lb.l4` and `net.lb.health-check` are both `supported` in the matrix with
    `check:` evidence (capability-matrix.md:159-160).

ADR-0114 recorded a second case, ADR-0084 (inter-node overlay), as the same defect, and
building this gate showed that it is NOT. Its status WORD is `Proposed`, but its status
TEXT says "PROVEN end-to-end on 2 real VMs … 0 % loss in both directions" in the very
next sentence. The ADR is honest about what is built; what lags is a decision the owner
has not taken, and "Proposed — implemented, awaiting the owner's GO" is a legitimate and
common state in this tree. So this gate reads the status TEXT and not the status word: a
word-based rule would have refused a dozen honest ADRs and been switched off, and it
would still have missed ADR-0066, which is `Accepted` and unbuilt in the same breath.

ADR-0114 wrote "The matrix won; the ADRs went stale" into its Context. That is the right
conclusion in the wrong place: prose in one ADR cannot stop the next planner opening the
other two and believing them. The matrix is
GENERATED from the code, so when the two disagree the matrix is the one telling the
truth, and a stale ADR is a plan-shaped lie about what still has to be built.

HOW THE LINK IS MADE. Nothing in this tree derives which ADR owns which capability, and
the cells do not cite the ADRs that matter — a citation-based check finds 107 cells
naming 12 ADRs and none of the two above, so it would have been green through the whole
defect. The link therefore has to be DECLARED, by the ADR, in its own header:

    - **Capabilities:** `net.lb.l4`, `net.lb.health-check`

Only an ADR that declares one is checked. That is deliberate: a gate that guessed the
mapping from titles would be wrong often enough to be switched off, and an ADR that owns
no capability key has nothing to contradict.

THE EXCEPTIONS are the two contradictions above, declared as data instead of prose. Each
names what removes it, which is the owner deciding — this gate does not flip an ADR's
status for him, and it does not demote a cell the code has evidence for.

  python3 scripts/capability_adr_gate.py

stdlib only, like the other Python gates.
"""

from __future__ import annotations

import importlib.util
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ADR_DIR = ROOT / "docs" / "adr"
MATRIX = ROOT / "docs" / "providers" / "capability-matrix.md"

# The cell states of ADR-0050, in the order the matrix's own legend lists them.
STATES = (
    "supported",
    "partial",
    "unsupported-by-provider",
    "requires-external-component",
    "not-implemented",
)

# A capability a provider has built and exercised. `partial` is NOT here: it means
# "implemented with a written limit, or without live proof", which an ADR still calling
# itself a plan does not contradict as sharply — the planner reading `partial` goes and
# looks, which is the behaviour we want anyway.
PROVED = ("supported",)

# The ADR header line that declares which capability keys an ADR owns.
DECLARES = re.compile(r"^-?\s*\*\*capabilities:?\*\*:?\s*(.+)$", re.I)
KEY = re.compile(r"`([a-z0-9][a-z0-9.\-]*)`")

# The suffix of a review translation of an ADR, which is never the canonical file.
TWIN = ".pt-AO."

# An ADR saying, in its status, that the thing is not built. Deliberately a closed list
# of phrases rather than a status WORD: ADR-0066 is `Accepted` and still says "Nothing
# implemented yet" in the same breath, so the word alone would have missed it.
UNBUILT = re.compile(
    r"nothing\s+(?:is\s+)?implemented"
    r"|not\s+(?:yet\s+)?implemented"
    r"|design\s+only"
    r"|nada\s+(?:est[áa]\s+)?implementado"
    r"|n[ãa]o\s+implementado",
    re.I,
)

# Known contradictions, each naming what removes it. A key is `ADR-NNNN/capability`.
#
# EMPTY, and that is the point: the two entries this gate shipped with were both ADR-0066, and the
# owner closed them on 2026-12-06 by making its status say what the code does (F1–F3 built, 31 e2e
# leaves, D9's retirements gone with tombstones). An exception is a receipt for a contradiction
# somebody has SEEN, not a place to park one — `stale_exceptions` refuses any entry that has
# stopped describing something, so a receipt cannot outlive its cause.
EXCEPTIONS: dict[str, str] = {}

def _adr_status_gate():
    """The ADR status parser, imported rather than written a second time.

    `status_of` already handles the three shapes this tree's ADRs use (`- **Status:**`,
    `**Status: …**` with the closing stars mid-line, and a `## Status` heading with the
    status in the paragraph under it). A second copy here would drift from it, which is
    the defect this repository keeps paying for.
    """
    spec = importlib.util.spec_from_file_location(
        "adr_status_gate", Path(__file__).resolve().parent / "adr_status_gate.py"
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def proved_capabilities() -> dict[str, list[str]]:
    """`capability -> [the providers whose cell is `supported`]`, from the matrix.

    The provider names come from the HEADER of the table the row is in, not from the cell.
    The matrix holds three capability tables with different provider columns (measured:
    `cloud-hypervisor|libvirt|proxmox|linux`, `linux|proxmox|opnsense (gateway)`, and
    `linux` alone), so a fixed column list would name the wrong provider; reading the first
    word of the cell instead — which the first version of this gate did — names the STATE,
    and the refusal read «supported in the capability matrix for supported».
    """
    out: dict[str, list[str]] = {}
    if not MATRIX.exists():
        return out
    providers: list[str] = []
    for line in MATRIX.read_text(encoding="utf-8").splitlines():
        if not line.startswith("|"):
            continue
        cells = [c.strip() for c in line.split("|")[1:-1]]
        if len(cells) >= 3 and cells[0] == "domain" and cells[1] == "capability":
            providers = cells[2:]
            continue
        if len(cells) < 3:
            continue
        m = KEY.fullmatch(cells[1])
        if not m:
            continue
        cap = m.group(1)
        for i, c in enumerate(cells[2:]):
            state = next((s for s in STATES if c.startswith(s)), None)
            if state in PROVED:
                name = providers[i] if i < len(providers) else f"column {i + 3}"
                out.setdefault(cap, []).append(name)
    return out


def declarations() -> dict[str, tuple[str, list[str], str]]:
    """`ADR-NNNN -> (file, capability keys, status text)` for every ADR that declares."""
    gate = _adr_status_gate()
    out: dict[str, tuple[str, list[str], str]] = {}
    for src in sorted(ADR_DIR.glob("[0-9][0-9][0-9][0-9]-*.md")):
        # A translation twin (`0066-l4-load-balancer.pt-AO.md`) carries the same decisions and
        # is explicitly NOT canonical. It is skipped because the key here is the ADR number: the
        # twin sorts after its canonical file, so it would overwrite it, and a twin whose status
        # lagged would mask the real one. Measured: 4 twins in this tree.
        if TWIN in src.name:
            continue
        lines = src.read_text(encoding="utf-8").splitlines()
        keys: list[str] = []
        for line in lines[:40]:
            m = DECLARES.match(line)
            if m:
                keys = KEY.findall(m.group(1))
                break
        if not keys:
            continue
        _, status = gate.status_of(lines)
        number = f"ADR-{src.name[:4]}"
        out[number] = (src.name, keys, status)
    return out


def check() -> list[str]:
    """One line per ADR that calls itself unbuilt while owning a proved capability."""
    proved = proved_capabilities()
    bad: list[str] = []
    for number, (name, keys, status) in sorted(declarations().items()):
        if not UNBUILT.search(status):
            continue
        for cap in keys:
            providers = proved.get(cap)
            if not providers:
                continue
            if f"{number}/{cap}" in EXCEPTIONS:
                continue
            bad.append(
                f"{number} ({name}) says it is not implemented, but `{cap}` is "
                f"`supported` in the capability matrix for {', '.join(providers)}"
            )
    return bad


def stale_exceptions() -> list[str]:
    """Declared exceptions that no longer describe anything.

    An exception that has stopped being true is worse than no exception: it is a note
    saying «we know» about a contradiction that is gone, and it hides the next one that
    takes its place. The same rule `arch_fitness.py` and `ci_coverage_gate.py` apply to
    their own declarations.
    """
    proved = proved_capabilities()
    decl = declarations()
    dead: list[str] = []
    for key in sorted(EXCEPTIONS):
        number, cap = key.split("/", 1)
        entry = decl.get(number)
        if entry is None:
            dead.append(f"{key}: {number} no longer declares any capability — drop it")
            continue
        _, keys, status = entry
        if cap not in keys:
            dead.append(f"{key}: {number} no longer declares `{cap}` — drop it")
        elif not UNBUILT.search(status):
            dead.append(
                f"{key}: {number} no longer says it is unimplemented — the contradiction "
                "is resolved, so drop the exception"
            )
        elif cap not in proved:
            dead.append(f"{key}: `{cap}` is no longer `supported` anywhere — drop it")
    return dead


def main() -> int:
    problems = check() + stale_exceptions()
    if problems:
        print("The ADRs and the capability matrix disagree:")
        for line in problems:
            print(f"  {line}")
        print()
        print(
            "The matrix is generated from the code, so it is the one telling the truth and\n"
            "the ADR is a plan-shaped lie about work that is already done — which is how the\n"
            "regional phase came to be planned against a baseline wrong by two features.\n"
            "Update the ADR's status to what the code does, or declare the pair in\n"
            "`EXCEPTIONS` with what removes it."
        )
        return 1
    decl = declarations()
    caps = sum(len(k) for _, k, _ in decl.values())
    print(
        f"ok — {len(decl)} ADR(s) declare {caps} capability key(s); none calls itself "
        f"unimplemented while the matrix proves it ({len(EXCEPTIONS)} declared exception(s))"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
