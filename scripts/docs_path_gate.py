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
    reports in `docs/` cite the paths of the version they describe. Rewriting them would erase the record. `reports/`
    is not in TARGETS at all, on the same grounds.
  * A BARE file name with no line number. Measured 2026-12-14 across the ADRs:
    101 occurrences of 31 names that the tree does not hold, and they are prose
    about files that are not ours to hold — `providers.yaml` (33), `config.json`
    (15), `policy.json` (8), `plan.json`, `auth.json` are what the engine reads
    and writes on a node. Anchoring there would buy nothing and cost a hundred
    false positives.
  * Whether the LINE a citation names is inside the file. Measured the same
    day: of 118 `name.ext:line` citations whose file resolves, 0 point past the
    end — and it would not have caught ADR-0134 either, whose 2581 sits well
    inside an 8109-line file. So it catches nothing, and it would start failing
    the day a file SHRINKS below a number an accepted ADR wrote down correctly
    — manufacturing false positives in a dated record, which is the one thing
    this gate must not do.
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

The ADRs are in TARGETS since 2026-12-14, and the reason is ADR-0134. It was
accepted, merged, and said the per-stack lock was "acquired by `apply`
(`stack.rs:2581`), `prune` (`:3656`) and `destroy` (`:3728`)" — the lock is
acquired by nothing, and the row was corrected in #1456. `docs/adr/*.md` sat
one level below the `docs/*.md` in TARGETS, so it was out of scope, and
`docs_cli_gate.py` does not read the ADRs either.

**This gate would not have caught that citation, and does not claim to.** The
correction note in ADR-0134 says "there is no `stack.rs` in this tree"; measured
2026-12-14, there is — `bins/delonix/src/cmd/stack.rs`, 8109 lines, cited by
that same ADR two lines further down as `stack.rs:438`. So the name resolves,
2581 is inside the file, and what was false is what the line was said to
CONTAIN. No check over paths can see that. What the ADRs being in scope buys is
the next one: a path this tree does not hold at all now fails, which was proved
on the way in — `crates/contexts/delonix-stack/src/app/inexistente.rs` added to
ADR-0134 left every gate green before the change and fails the gate after it.

Two things were measured before widening it, because an ADR is a DATED record
and a path that was true when it was written is not a defect:

  * **128 (file, path) pairs** in 58 ADRs cite something the tree no longer
    holds — 58 moved by a `git mv` the gate can follow, 65 removed outright,
    and the 5 of the next bullet. Every one is in `docs_path_allow.tsv` with
    its reason, and the
    shrink-only rule applies to them like to any other: fix the prose and the
    line must go. They are NOT a licence to cite anything — a path that a
    future ADR invents is not on that list, which is the whole point.
  * **5 pairs cite a path that never existed in any commit**, which is what a
    fabrication looks like. All five turned out to be honest prose — a path
    in the `delonix-paas` repo, cloud-hypervisor's own `docs/live_migration.md`
    "upstream", a row of ADR-0134's naming table showing what a CRI binary
    WOULD be called, and `crates/proxmox → crates/vm` written as shorthand for
    a dependency direction. So ADR-0134 was the only fabrication, and the gate
    now stands between the next one and `main`.

A bare `name.rs:2581` is checked too, for the half of the shape the paths miss:
the citation that caused all this is a FILE NAME, and nothing above reads one.
It does not catch ADR-0134 — `stack.rs` exists, see above — so what it is worth
was measured on its own terms, and it is the cheapest check here: across every
file in TARGETS, 141 citations of that shape and exactly 2 names the tree does
not bear, both of them `rcgen`'s own source quoted in ADR-0108. A name followed
by `:<line>` is a claim about a line of our source, which a name alone is not;
that distinction is what keeps 101 false positives out (see below). The check
is deliberately weak: SOME file in the tree must bear that name. It does not
try to guess which, because 34 of the 95 such citations in the ADRs name a file
the tree holds several of, and a gate that guesses is a gate that argues.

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
import os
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
    # The ADRs. They sit one level below `docs/*.md`, so they were out of scope
    # until ADR-0134 was accepted and merged carrying a citation that was not
    # true — see the docstring for what widening it cost (128 declared
    # exceptions, measured before the change, every one a dated record and not
    # a licence) and for what it does NOT catch.
    "docs/adr/*.md",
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


# A bare file name followed by a LINE NUMBER: `stack.rs:2581`. Not a path, so
# nothing above sees it. That is the shape ADR-0134's citation had — though not
# that citation, which names a file the tree does hold; see the module
# docstring. The `:<line>` is the whole discriminator: a name
# alone is prose about a file that need not be ours (measured: `providers.yaml`,
# `config.json`, `policy.json` and 28 more, 101 occurrences, all of them files
# the ENGINE reads on a node), while a name with a line is an assertion about a
# line of OUR source. The extensions are the ones where a line number means
# something to a reader; `.json`/`.yaml` are left out for the same reason.
BARELINE = re.compile(
    r"(?<![\w/.\-])([A-Za-z0-9_\-]+\.(?:rs|py|sh|toml|proto)):(\d+)(?![\w.])"
)


# A markdown link: the target, and the optional title after it is discarded.
# An image's source `![alt](src)` IS matched and IS checked — a missing image is
# a 404 like any other, and today's handbook has none that is relative, so this
# costs nothing and holds the line for the first one. The lookahead drops the
# OUTER half of a nested badge (`[![alt](img)](url)`), whose target is a URL in
# every case now in the tree; the inner image is still checked.
MDLINK = re.compile(r"\[(?!\s*!)[^\]\n]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")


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


def tree_file_names() -> set[str]:
    """Every file name in the tree, for the bare-name check.

    Walked from the filesystem, not read from `git ls-files`: the gate must
    behave identically in its own tests, which run it in a throwaway tree that
    is not a repository at all. The pruned directories are the ones a build or
    a tool fills — a stale `target/` holding a name the sources dropped would
    make the check quietly weaker, which is worse than noisy.
    """
    names: set[str] = set()
    skip = {".git", "target", "node_modules", "__pycache__", ".venv", "venv"}
    for _dirpath, dirnames, filenames in os.walk(ROOT):
        dirnames[:] = [d for d in dirnames if d not in skip]
        names.update(filenames)
    return names


def bare_citations(files: list[Path]):
    """(file, line number, bare name, the line it names) for every `name.rs:12`.

    One citation per NAME per line, like `citations`: `store.rs:943`, `:954`
    and `:967` on one line is one claim about `store.rs`, and only the first
    carries the name at all.
    """
    for p in files:
        rel = p.relative_to(ROOT).as_posix()
        for i, line in enumerate(
                p.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
            seen_here: set[str] = set()
            for m in BARELINE.finditer(line):
                if m.group(1) in seen_here:
                    continue
                seen_here.add(m.group(1))
                yield rel, i, m.group(1), int(m.group(2))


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

    # The tree's file names are only walked when something asks for them, and
    # only once: a green run with no bare citation pays nothing.
    names: set[str] | None = None
    bare: list[tuple[str, int, str, int]] = []
    nbare = 0
    for rel, line, name, cited_line in bare_citations(files):
        nbare += 1
        if args.list:
            print(f"  {rel}:{line}\t{name}:{cited_line}")
        if names is None:
            names = tree_file_names()
        if name in names:
            continue
        if (rel, name) in allow:
            used.add((rel, name))
            continue
        bare.append((rel, line, name, cited_line))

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
        # The bare name WITHOUT its line number, because that is the key: an
        # accepted ADR's line numbers are not going to be renumbered, but a
        # citation that moves to another line must not silently need a new
        # exception.
        for rel, _line, name, _cited_line in bare:
            print(f"{rel}\t{name}\t")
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

    if bare:
        print(
            f"FAILURE: {len(bare)} citation(s) of a file NAME with a line "
            "number, where the tree holds no file by that name:",
            file=sys.stderr,
        )
        for rel, line, name, cited_line in bare:
            print(f"  {rel}:{line}\t{name}\t(cited as {name}:{cited_line})",
                  file=sys.stderr)
        print(
            "  (a bare name with a line number is a claim about a line of OUR "
            "source, and this says the tree\n   holds no file of that name at "
            "all — so either it moved and was renamed, or it was never ours.\n"
            "   Write the path from the repo root, or — if the file belongs to "
            "another repo or an upstream\n   project — declare the NAME in "
            "scripts/docs_path_allow.tsv with the reason)",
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
            f"({paths} distinct) exist in the tree, the {nbare} file names it "
            f"cites with a line number are names the tree holds, and its "
            f"{nlinks} relative links resolve ({len(allow)} declared "
            f"exceptions)"
        )
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
