#!/usr/bin/env python3
"""Documentation gate: every source path cited in the CURRENT documentation
must exist in the tree.

It exists because a pure `git mv` is invisible to every other gate. On
2026-11-04 two refactors landed, both of them moves and nothing else —
`bins/delonix-runtime-bin/` became `bins/delonix/` (dd56221c), and the compute
and stack contexts were split into `src/domain/` and `src/app/` (ace3d5bd).
Measured 2026-12-03, a month later: **1325 citations across 108 distinct paths**
still pointed at the old locations, with every gate green. One of them was a
constant in `docs/gen.py`, so 69 published command pages each carried a 404
link to GitHub.

The reason nothing caught it is worth stating, because the message of the
neighbouring gate invites the opposite conclusion: `docs_cli_gate.py` reports
that "the N citations in the current documentation resolve against the tree",
and those citations are `delonix <subcommand>` INVOCATIONS checked against the
binary's command tree. Nothing checked file paths. This gate is that half.

It checks a second thing, for the same reason and in the same pass: that every
RELATIVE MARKDOWN LINK in those files resolves. A cited path and a link target
fail differently — a path goes stale when the file moves, a link goes stale when
the DOCUMENT moves, and the second is what a translation does by construction.
Measured 2026-12-04: 28 dead links in the live handbook, 27 of them because two
pages of the `fr-FR` translation were copied from `docs/dev/*.md` keeping the
English `../adr/…`, which from `docs/dev/fr-FR/` is one level short. Its sibling
translations `pt-AO` and `zh-CN` get it right in all 18 files, so nothing but a
check tells you which of the three is the odd one.

    python3 scripts/docs_path_gate.py             # checks (exit 1 on orphans)
    python3 scripts/docs_path_gate.py --list      # every citation and where it is
    python3 scripts/docs_path_gate.py --suggest   # TSV lines to paste into the allow file

On failure the gate does not just say no: it reads the rename history
(`git log -M --diff-filter=R`) and, when the cited path was moved rather than
deleted, prints where it went. A directory has no rename record of its own, so
its files vote — see `where_the_directory_went`. A move is the common case and the fix is then
mechanical, which is the point — the gate has to be cheaper to obey than to
work around. On CI's `fetch-depth: 1` checkout there is no history to read, so
instead of going quiet the gate says that is why and points you at a full
clone.

What is NOT checked, and why:

  * The same dated historical record `docs_cli_gate.py` leaves alone, for the
    same reason: `docs/releases/*`, `docs/RELEASES.md` and the two measurement
    reports in `docs/` cite the paths of the version they describe. Rewriting them would erase the record. ADRs and
    `reports/` are not in TARGETS at all, on the same grounds.
  * `docs/handbook/**` is generated from `docs/dev/**` by
    `scripts/dev_docs_site.py`; checking the source is enough, and checking the
    output would just report every finding twice.
  * A citation is a path-shaped token under one of the tree's top-level
    directories, ending in a known source extension — plus, since the
    directory sweep, a bare directory under `crates/` or `bins/`, which is
    what a crate rename moves. Prose and URLs to other projects are not
    citations and no attempt is made to resolve them. A bare directory
    anywhere else is not one either: prose says `docs/dev` and `scripts/`
    constantly and those exist, so anchoring there would buy nothing.
  * `tests/...` is NOT one of those top-level directories, even though the tree
    has a `tests/`, because in this repo's prose a bare `tests/live.rs` means
    "the crate's `tests/live.rs`" and the gate cannot tell that from a path
    relative to the root. Measured 2026-12-03: of 19 distinct `tests/…`
    citations, 1 resolved against the root and 18 were crate-relative. Keeping
    the anchor would buy one path of coverage and cost eighteen false positives,
    so the trade is made the other way and stated here.

Deliberate citations of paths that do not exist — a placeholder like
`docs/adr/NNNN-title.md`, a path inside a project the CLI GENERATES rather than
inside this repo, a sentence whose subject is a file having been removed — go in
`scripts/docs_path_allow.tsv`, one line each, WITH the reason. There is no
`--update`: an exception that writes itself is debt with nobody's name on it.
An exception that no longer matches any citation is also a failure, so the list
can only shrink as the prose is fixed.
"""

from __future__ import annotations

import argparse
import functools
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ALLOW = Path(__file__).resolve().parent / "docs_path_allow.tsv"

# Mirrors `docs_cli_gate.py`'s EXCLUDE, deliberately: the two gates disagreeing
# about what "current documentation" means is a bug waiting to be argued about.
EXCLUDE = (
    "docs/releases/",
    "docs/RELEASES.md",
    "docs/measured-comparison.md",
    "docs/cri-conformance.md",
    # Generated from docs/dev by scripts/dev_docs_site.py — see the docstring.
    "docs/handbook/",
)

TARGETS = (
    "docs/*.md",
    "docs/*.html",
    # The generated command pages: `docs/gen.py` builds a GitHub link per page
    # from one constant, and when that constant went stale 69 pages served a
    # 404 each. Scanning the output is what catches a generator's own drift.
    "docs/commands/*.html",
    "docs/testing/*.md",
    # The contributor handbook and its translations, same reasoning as the CLI
    # gate: a stale path here sends every new contributor to a 404 on day one.
    "docs/dev/*.md",
    "docs/dev/*/*.md",
    # The agent contract. 21 of the stale citations measured in 2026-12 were
    # here, and this is the file an agent reads before touching the tree.
    "AGENTS.md",
    "CONTRIBUTING.md",
    "README.rst",
    "scripts/**/*.md",
)

# A citation is anchored on a top-level directory of the tree, so that neither
# `src/main.rs` (which directory?) nor `github.com/other/project/src/lib.rs`
# (not ours) is read as one. The extension list is closed on purpose: adding one
# is a deliberate act, not something a new file type does to the gate silently.
TOP = (
    "crates|bins|scripts|dist|examples|images|docs|proto|fuzz|editors"
    "|third_party|\\.github"
)
EXT = "rs|py|toml|sh|ya?ml|json|md|html|rst|service|lock|proto"
# The lookbehind, not `\b`: `userData: "@/etc/delonix/examples/user-data.yaml"`
# is an absolute path on the HOST, and `\b` happily matched its tail as though
# the repo had an `examples/user-data.yaml`. A citation of ours starts a path.
CITE = re.compile(
    r"(?<![\w/.\-])((?:" + TOP + r")/[A-Za-z0-9_.\-/]*[A-Za-z0-9_\-]\.(?:"
    + EXT + r"))"
)

# ...but that lookbehind would also throw away the one citation this gate was
# written for. `docs/gen.py` links each command page at
# `github.com/ngolacloud/delonix/blob/main/<path>`, and there the path is
# preceded by a `/` just like the host path above. So the repo's own blob and
# tree URLs get their own pattern, where `blob/<ref>/` says the rest IS a path
# in this tree — no guessing needed.
GITHUB = re.compile(
    r"github\.com/ngolacloud/delonix/(?:blob|tree|raw)/[^/\s\"'<>]+/"
    r"([A-Za-z0-9_.\-/]*[A-Za-z0-9_\-]\.(?:" + EXT + r"))"
)


# A crate or binary DIRECTORY, cited without a file. The anchors stop at
# `crates/` and `bins/` on purpose: prose says `docs/dev` and `scripts/` all the
# time and those exist, while a crate directory is exactly what a rename moves.
# Measured 2026-12-03, after the file citations were fixed: of 384 directory
# citations in the current documentation, 46 pointed at nothing — six crate
# directories that `git mv` had moved (`bins/delonix-runtime-bin`,
# `crates/providers/delonix-proxmox` and four more) and one placeholder.
DIRC = re.compile(
    r"(?<![\w/.\-])((?:crates|bins)/[A-Za-z0-9_\-]+(?:/[A-Za-z0-9_\-]+)*)"
    r"(?![\w/.\-])"
)


# A markdown link: the target, and the optional title after it is discarded.
# An image's source `![alt](src)` IS matched and IS checked — a missing image is
# a 404 like any other, and today's handbook has none that is relative, so this
# costs nothing and holds the line for the first one. The lookahead drops the
# OUTER half of a nested badge (`[![alt](img)](url)`), whose target is a URL in
# every case now in the tree; the inner image is still checked.
MDLINK = re.compile(r"\[(?!\s*!)[^\]\n]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")


# The symbol a citation names after the path: `.../lib.rs:cpu_quota_micros`.
# `CITE` stops at the extension, so the path check alone cannot see a function
# that MOVED to another crate while its old file stayed — the file still exists
# and the stale citation passes. Measured 2026-12-18 on `b0b179033`: of the 905
# citations carrying a symbol, 46 named something that is NOT in the file cited —
# five VM knobs that moved from `delonix-vm` to the two VMM providers,
# `socket_path` that moved to `delonix-pool-helper`, `dashstats.rs:collect` whose
# file is gone, and two symbols (`NetworkProvider`, `ipv6_sdn_enabled`) that are
# no longer anywhere in the tree. The same rot `DIRC` catches for directories,
# one level deeper.
SYMBOL = re.compile(r":([A-Za-z_][A-Za-z0-9_]*)")


def collect() -> list[Path]:
    """The files whose citations this gate owns, in a stable order."""
    seen: list[Path] = []
    for pattern in TARGETS:
        for p in sorted(ROOT.glob(pattern)):
            rel = p.relative_to(ROOT).as_posix()
            if any(rel.startswith(x) for x in EXCLUDE):
                continue
            if p.is_file() and p not in seen:
                seen.append(p)
    return seen


def citations(files: list[Path]):
    """(file, line number, cited path) for every path-shaped token found."""
    for p in files:
        rel = p.relative_to(ROOT).as_posix()
        text = p.read_text(encoding="utf-8", errors="replace")
        for i, line in enumerate(text.splitlines(), 1):
            seen_here: set[str] = set()
            for pattern in (CITE, GITHUB, DIRC):
                for m in pattern.finditer(line):
                    # A blob URL matches both patterns on some lines; one
                    # citation per path per line, so counts stay honest.
                    if m.group(1) not in seen_here:
                        seen_here.add(m.group(1))
                        yield rel, i, m.group(1)


def symbol_citations(files: list[Path]):
    """(file, line, cited path, symbol) for every `<path>:<symbol>` citation.

    Separate from `citations()` on purpose, not folded into it: that generator
    de-duplicates by PATH per line, which is what keeps the count in the ok line
    honest, and one line citing the same file twice with two different symbols is
    a real thing in the environment-variable tables. Only `CITE` is read here —
    `GITHUB` is a URL and `DIRC` is a directory, neither of which carries a symbol.
    """
    for p in files:
        rel = p.relative_to(ROOT).as_posix()
        text = p.read_text(encoding="utf-8", errors="replace")
        for i, line in enumerate(text.splitlines(), 1):
            for m in CITE.finditer(line):
                # `.match(pos)` anchors at pos; `^` would not, outside MULTILINE.
                sm = SYMBOL.match(line, m.end())
                if sm:
                    yield rel, i, m.group(1), sm.group(1)


@functools.lru_cache(maxsize=None)
def _text_of(path: str) -> str:
    """The text of a cited file, read once.

    The 905 symbol citations in today's documentation point at 114 distinct
    files — `delonix-vm/src/lib.rs` alone, 158 KiB, is cited dozens of times —
    so reading per citation re-read the same megabytes eight times over.
    """
    return Path(path).read_text(encoding="utf-8", errors="replace")


def symbol_in_file(path: Path, symbol: str) -> bool:
    """Whether `symbol` appears in `path` at all, as a whole word.

    A word match, NOT a definition match. Demanding `fn <symbol>` would mean
    teaching this gate Rust, Python, shell and YAML, and would then reject a
    legitimate citation of a macro-generated or re-exported name. This is the
    weakest check that still catches the one thing it is for: a symbol that is
    not in the file the documentation sends the reader to.
    """
    if not path.is_file():
        return True
    body = _text_of(str(path))
    return re.search(r"\b" + re.escape(symbol) + r"\b", body) is not None


def where_the_symbols_live(symbols: set[str]) -> dict[str, str]:
    """For each symbol, where it is under `crates/` or `bins/`, phrased as a hint.

    ONE walk of the tree for all of them, not one per citation: asking the
    question per citation took 47 s on the 46 this check first caught, which is
    a gate nobody runs twice. A green run never calls this at all.

    It counts before it names, because a bare name is not always a locator: of
    those 46, one named `collect`, which is in 340 files. Pointing at the first
    of them as though it were the answer is worse than saying nothing, so past a
    handful the hint reports the breadth and leaves the reader to it.
    """
    pats = {s: re.compile(r"\b" + re.escape(s) + r"\b") for s in symbols}
    hits: dict[str, list[str]] = {s: [] for s in symbols}
    live = set(symbols)
    for top in ("crates", "bins"):
        for f in sorted((ROOT / top).rglob("*.rs")):
            if not live:
                break
            body = f.read_text(encoding="utf-8", errors="replace")
            rel = f.relative_to(ROOT).as_posix()
            for s in tuple(live):
                if pats[s].search(body):
                    hits[s].append(rel)
                    if len(hits[s]) > 5:
                        live.discard(s)
        if not live:
            break

    out: dict[str, str] = {}
    for s in symbols:
        h = hits[s]
        if len(h) > 5:
            out[s] = ("it is a common word — in more than 5 files under crates/ "
                      "and bins/, so this cannot say which")
        elif not h:
            out[s] = "it is nowhere under crates/ or bins/"
        elif len(h) == 1:
            out[s] = f"it is in {h[0]}"
        else:
            out[s] = f"it is in {h[0]} and {len(h) - 1} other file(s)"
    return out


def links(files: list[Path]):
    """(file, line number, target) for every relative markdown link found.

    Only `.md` files: the `.html` under `docs/` is generated by `docs/gen.py`
    and its internal hrefs are the generator's business, checked by
    `docs_command_gate.py` against the command tree.
    """
    for p in files:
        if p.suffix != ".md":
            continue
        rel = p.relative_to(ROOT).as_posix()
        for n, line in enumerate(
                p.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
            for m in MDLINK.finditer(line):
                target = m.group(1)
                # Not relative: another site, an in-page anchor, an address.
                if "://" in target or target.startswith(("#", "mailto:", "tel:", "/")):
                    continue
                yield rel, n, target


def link_resolves(rel: str, target: str) -> bool:
    """Whether `target`, read from the document `rel`, points at something."""
    path = target.split("#", 1)[0].split("?", 1)[0]
    if not path:
        return True                      # a bare `#anchor` is the same document
    here = (ROOT / rel).parent
    try:
        return (here / path).resolve().exists()
    except OSError:
        return False


def where_the_link_should_point(rel: str, target: str) -> str | None:
    """The same target at the depth that resolves, when exactly one does.

    The common mistake has one shape: the document moved a level down (a
    translation into `docs/dev/<lang>/`) and kept the link it was copied from.
    So the hint worth printing is the same path with the `../` count corrected,
    and it is only printed when a single depth works — several would be a guess.
    """
    path = target.split("#", 1)[0].split("?", 1)[0]
    frag = target[len(path):]
    bare = re.sub(r"^(?:\.\.?/)+", "", path)
    if not bare:
        return None
    here = (ROOT / rel).parent
    hits = [k for k in range(0, 5)
            if (here / ("../" * k) / bare).resolve().exists()]
    if len(hits) != 1:
        return None
    return ("../" * hits[0]) + bare + frag


def read_allow() -> dict[tuple[str, str], str]:
    """`<file>\\t<cited path>\\t<reason>`, the same shape as docs_cli_allow.tsv."""
    if not ALLOW.exists():
        return {}
    out: dict[tuple[str, str], str] = {}
    for raw in ALLOW.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 3 or not parts[2].strip():
            sys.exit(
                f"docs_path_allow.tsv: 3 TAB-separated columns, the third a "
                f"reason — {raw!r}"
            )
        out[(parts[0], parts[1])] = parts[2]
    return out


def is_shallow() -> bool:
    """True on a `fetch-depth: 1` checkout, which is what CI runs.

    Worth asking before promising a hint: a shallow clone has one commit, so
    the rename history is empty and `where_it_went` can say nothing. The gate
    still fails correctly — it just cannot tell you where the file went, and
    saying WHY beats going quiet in the place most people read the failure.
    """
    try:
        out = subprocess.run(
            ["git", "rev-parse", "--is-shallow-repository"],
            cwd=ROOT, capture_output=True, text=True, check=True,
        ).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return False
    return out == "true"


def rename_map() -> dict[str, str]:
    """Every rename git recorded, chained oldest-to-newest.

    Only called when there is something to explain: it walks the whole history
    and there is no reason to pay for that on a green run.
    """
    try:
        raw = subprocess.run(
            ["git", "log", "-M", "--reverse", "--name-status",
             "--diff-filter=R", "--format="],
            cwd=ROOT, capture_output=True, text=True, check=True,
        ).stdout
    except (OSError, subprocess.CalledProcessError):
        return {}
    step: dict[str, str] = {}
    for line in raw.splitlines():
        f = line.split("\t")
        if len(f) == 3 and f[0].startswith("R"):
            step[f[1]] = f[2]
    return step


def where_the_directory_went(cited: str, step: dict[str, str]) -> str | None:
    """Where a MOVED directory ended up, decided by its own files.

    A directory has no rename record of its own, so its files vote: for every
    old path under `cited`, follow it to today and, when the new path keeps the
    same suffix, the prefix it kept is a candidate. The suffix test is what
    makes this safe — `bins/delonix-runtime-bin`'s 887 files later scattered
    across the tree, and a plain common-prefix of the destinations collapses to
    nothing, while 886 of them still agree on `bins/delonix`.
    """
    votes: dict[str, int] = {}
    for old in step:
        if not old.startswith(cited + "/"):
            continue
        suffix = old[len(cited) + 1:]
        new = where_it_resolves(old, step)
        if new and new.endswith("/" + suffix):
            cand = new[: -(len(suffix) + 1)]
            if (ROOT / cand).is_dir():
                votes[cand] = votes.get(cand, 0) + 1
    if not votes:
        return None
    best = max(votes, key=lambda k: votes[k])
    # A thin majority means the directory was split, not moved; saying nothing
    # beats sending the reader to one of several places.
    return best if votes[best] / sum(votes.values()) >= 0.9 else None


def where_it_resolves(cited: str, step: dict[str, str]) -> str | None:
    """Follow `cited` through the renames until a path that exists today."""
    seen: set[str] = set()
    cur = cited
    for _ in range(40):
        if (ROOT / cur).exists():
            return cur
        nxt = step.get(cur)
        if nxt is None or nxt in seen:
            return None
        seen.add(cur)
        cur = nxt
    return None


def where_it_went(cited: str, step: dict[str, str]) -> str | None:
    """Follow `cited` through the renames until a path that exists today."""
    seen: set[str] = set()
    cur = cited
    for _ in range(40):
        if (ROOT / cur).exists():
            return cur if cur != cited else None
        nxt = step.get(cur)
        if nxt is None or nxt in seen:
            return None
        seen.add(cur)
        cur = nxt
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--list", action="store_true",
                    help="show every citation and where it is")
    ap.add_argument("--suggest", action="store_true",
                    help="print TSV lines for the orphans, reason left blank")
    args = ap.parse_args()

    files = collect()
    allow = read_allow()
    total = 0
    orphans: list[tuple[str, int, str]] = []
    used: set[tuple[str, str]] = set()

    for rel, line, cited in citations(files):
        total += 1
        if args.list:
            print(f"  {rel}:{line}\t{cited}")
        if (ROOT / cited).exists():
            continue
        if (rel, cited) in allow:
            used.add((rel, cited))
            continue
        orphans.append((rel, line, cited))

    ghosts: list[tuple[str, int, str, str]] = []
    nsym = 0
    for rel, line, cited, sym in symbol_citations(files):
        nsym += 1
        if not (ROOT / cited).exists():
            continue  # already an orphan; its PATH is the finding, not its symbol
        if symbol_in_file(ROOT / cited, sym):
            continue
        key = (rel, f"{cited}:{sym}")
        if key in allow:
            used.add(key)
            continue
        ghosts.append((rel, line, cited, sym))

    dead: list[tuple[str, int, str]] = []
    nlinks = 0
    for rel, line, target in links(files):
        nlinks += 1
        if args.list:
            print(f"  {rel}:{line}\t-> {target}")
        if link_resolves(rel, target):
            continue
        if (rel, target) in allow:
            used.add((rel, target))
            continue
        dead.append((rel, line, target))

    if args.suggest:
        for rel, _line, cited in orphans + dead:
            print(f"{rel}\t{cited}\t")
        for rel, _line, cited, sym in ghosts:
            print(f"{rel}\t{cited}:{sym}\t")
        return 0

    rc = 0
    if orphans:
        step = rename_map()
        print(
            f"FAILURE: {len(orphans)} citation(s) of a source path that is not "
            "in the tree:",
            file=sys.stderr,
        )
        for rel, line, cited in orphans:
            moved = (where_the_directory_went(cited, step)
                     if "." not in cited.rsplit("/", 1)[-1]
                     else where_it_went(cited, step))
            hint = f"  (git says it moved to {moved})" if moved else ""
            print(f"  {rel}:{line}\t{cited}{hint}", file=sys.stderr)
        print(
            "  (if the citation is deliberate — a placeholder, a path inside a "
            "project the CLI\n   generates, a sentence about a file that was "
            "removed — add it to scripts/docs_path_allow.tsv\n   WITH the "
            "reason)",
            file=sys.stderr,
        )
        if not step and is_shallow():
            print(
                "  (no «it moved to» above: this is a shallow checkout "
                "(`fetch-depth: 1`), so there is no\n   rename history to "
                "read. Run the gate in a full clone and it will tell you "
                "where each file went.)",
                file=sys.stderr,
            )
        rc = 1

    if ghosts:
        print(
            f"FAILURE: {len(ghosts)} citation(s) naming a symbol that is not in "
            "the file cited:",
            file=sys.stderr,
        )
        where = where_the_symbols_live({s for _r, _l, _c, s in ghosts})
        for rel, line, cited, sym in ghosts:
            print(f"  {rel}:{line}\t{cited}:{sym}  ({where[sym]})",
                  file=sys.stderr)
        print(
            "  (the path check cannot see this one: a function that moves to "
            "another crate leaves its\n   old file in place, so the citation "
            "still resolves. Fix the path, or — if the symbol is\n   "
            "deliberately named for something outside the tree — add "
            "«<file>\\t<path>:<symbol>\\t<reason>»\n   to "
            "scripts/docs_path_allow.tsv)",
            file=sys.stderr,
        )
        rc = 1

    if dead:
        print(
            f"FAILURE: {len(dead)} relative link(s) that do not resolve from "
            "the document holding them:",
            file=sys.stderr,
        )
        for rel, line, target in dead:
            fix = where_the_link_should_point(rel, target)
            hint = f"  (resolves as {fix})" if fix else ""
            print(f"  {rel}:{line}\t{target}{hint}", file=sys.stderr)
        print(
            "  (a translation under docs/dev/<lang>/ is one level deeper than "
            "the English it was\n   copied from, so its links need one more "
            "«../» — that is what «resolves as» above is)",
            file=sys.stderr,
        )
        rc = 1

    # Same rule as docs_cli_gate.py: an exception matching nothing is debt
    # posing as coverage. Removing the line is part of fixing the prose.
    stale = sorted(set(allow) - used)
    if stale:
        print(
            f"FAILURE: {len(stale)} exception(s) in docs_path_allow.tsv that no "
            "longer match any citation:",
            file=sys.stderr,
        )
        for rel, cited in stale:
            print(f"  {rel}\t{cited}", file=sys.stderr)
        rc = 1

    if rc == 0 and not args.list:
        paths = len({c for _r, _l, c in citations(files)})
        print(
            f"ok: the {total} source paths cited in the current documentation "
            f"({paths} distinct) exist in the tree, the {nsym} of them that name "
            f"a symbol name one the file holds, and its {nlinks} relative links "
            f"resolve ({len(allow)} declared exceptions)"
        )
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
