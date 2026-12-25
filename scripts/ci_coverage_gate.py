#!/usr/bin/env python3
"""Every CI job says, in this file, how it is run before pushing — or why it cannot be.

THE DEFECT THIS EXISTS FOR. `make gates` carried a comment listing the gates
"that need a built binary or external tools (contract/buf, cli-surface, clippy,
test, deny, fuzz, perf)". The comment was already wrong — `clippy` and `test`
ARE in `make ci` — and nothing compared it against `.github/workflows/ci.yml`.
Measured on 2026-12-05: 26 jobs in CI, and NINE gate scripts that CI runs and no
local target did. One of the nine was `docs_cli_gate.py`, which failed on PR
#1183; the only way to learn that was to push and read a job's log.

A comment cannot be wrong for long if a gate reads it. So the list moved here,
where it is data: this gate fails when a job in `ci.yml` has no entry, when an
entry names a `make` target that does not exist, when a gate script CI runs is
neither in a local target nor declared un-runnable with a reason, and when a
declared exception goes stale because CI stopped running that script. The point
is not that everything must run locally — `test-arm64` cannot, and saying so is
honest. The point is that the gap is MEASURED and NAMED instead of discovered
from a red pull request.

  python3 scripts/ci_coverage_gate.py            # the gate
  python3 scripts/ci_coverage_gate.py --report    # the honest picture, job by job

stdlib only, like the other Python gates.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CI = ROOT / ".github" / "workflows" / "ci.yml"
MAKEFILE = ROOT / "Makefile"

# The `make` targets whose recipes count as "this runs before pushing".
LOCAL_TARGETS = ("gates", "gate-tests", "gates-tools", "fmt-check", "lint", "test", "deny")

# ---------------------------------------------------------------------------
# How each CI job is covered locally. A value is either a `make` target, or
# "none: <reason>" for a job this host deliberately cannot reproduce.
#
# Adding a job to ci.yml without adding it here fails this gate. That is the
# whole mechanism: a new CI job cannot arrive silently without anyone deciding
# whether a developer can run it.
# ---------------------------------------------------------------------------
JOBS: dict[str, str] = {
    "fmt": "make fmt-check",
    "lang": "make gates",
    "capability": "make gates",
    "cli-exec": "make gates",
    "folhas": "make gates",
    "po-coverage": "make gates",
    "template-vm": "make gates",
    "installer-split": "make gates",
    "arch": "make gates",
    "version": "make gates",
    "vm-image-defaults": "make gates",
    "actions-pinned": "make gates",
    "ci-coverage": "make gates",
    "script-tests": "make gate-tests",
    "contract": "make gates-tools",
    "clippy": "make lint",
    "test": "make test",
    "deny": "make deny",
    # Compiles and tests the host client on macOS and Windows runners; `make lint`
    # and `make test` cover only the one of them they are run on.
    "host-client": "none: no single host is both macOS and Windows",
    # `docs_cli_gate.py` runs in `make gates`; the rest of this job needs the
    # release binary on PATH, so the job as a whole is not reproducible without
    # a release build, which is deliberately not what `make gates` promises.
    "cli-surface": "none: `cli-tree.sh --gate` and `docs_command_gate.py` read the "
    "RELEASE binary from `target/release`; only its `docs_cli_gate.py` half runs in "
    "`make gates`. Build with `cargo build --release -p delonix-bin` to run the rest.",
    "cli-parity": "none: the differential replays the two priority flows against a real "
    "docker AND a real podman, and refuses to pass with either missing — an "
    "all-skipped suite must never read as conforme.",
    "test-arm64": "none: needs an aarch64 host; the job asserts `uname -m` itself.",
    "fuzz": "none: needs nightly plus cargo-fuzz, and 60 s per target.",
    "perf-probe": "none: it measures the RUNNER's environment, so a local answer is "
    "about this machine and tells you nothing about the gate.",
    "perf": "none: compares a release build's bench against a baseline recorded on CI's "
    "hardware; a local number is not comparable to it.",
    "release-verify": "none: needs the release binary.",
    "vsix": "none: packages the editor extensions with npx/@vscode/vsce.",
    "official-images": "none: resolves the published tags over the network against ghcr.",
    "docs": "none: `gen.py` runs the RELEASE binary to generate the pages.",
}

# ---------------------------------------------------------------------------
# Gate scripts CI runs that no local target runs, each with the reason. An entry
# here that CI stopped running, or that a local target picked up, fails the gate:
# a declared exception that is no longer true is worse than none.
# ---------------------------------------------------------------------------
SCRIPTS_NOT_LOCAL: dict[str, str] = {
    "docs_command_gate.py": "reads the release binary from `target/release` (job `cli-surface`).",
    "gen_compatibility.py": "part of the `docs` job, which needs the release binary.",
    "release_verify.py": "inspects the release binary (job `release-verify`).",
    "bench_gate.py": "judges a `bench.sh --json` run against CI's baseline (job `perf`).",
    "official_images_gate.py": "queries ghcr over the network (job `official-images`).",
    "tmp_roots_gate.py": "judges the temp dir the `test` job gave cargo test; it needs "
    "that run's TMPDIR, which `make test` does not isolate.",
}


def ci_text() -> str:
    return CI.read_text(encoding="utf-8")


def ci_jobs() -> list[str]:
    """Job names: the 2-space-indented keys under the top-level `jobs:`."""
    text = ci_text()
    m = re.search(r"^jobs:\s*$", text, re.M)
    if not m:
        raise SystemExit("ci.yml has no top-level `jobs:` key")
    body = text[m.end() :]
    end = re.search(r"^[^\s#]", body, re.M)
    if end:
        body = body[: end.start()]
    return re.findall(r"^  ([A-Za-z0-9_-]+):\s*$", body, re.M)


def ci_scripts() -> dict[str, set[str]]:
    """script name -> the jobs that run it."""
    text = ci_text()
    m = re.search(r"^jobs:\s*$", text, re.M)
    body = text[m.end() :]
    out: dict[str, set[str]] = {}
    current = None
    for line in body.splitlines():
        job = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if job:
            current = job.group(1)
            continue
        if current is None:
            continue
        for s in re.findall(r"scripts/([A-Za-z0-9_]+\.py)", line):
            out.setdefault(s, set()).add(current)
    return out


# A rule's name, and NOT a `:=` assignment: without the lookahead, `CARGO:=cargo`
# reads as a target called `CARGO`, and JOBS could then name a "target" that is a
# variable and no rule at all.
_RULE = re.compile(r"^([A-Za-z0-9_-]+):(?!=)", re.M)


def make_target_list() -> list[str]:
    return _RULE.findall(MAKEFILE.read_text(encoding="utf-8"))


def make_targets() -> set[str]:
    return set(make_target_list())


def duplicate_targets() -> list[str]:
    """Targets the Makefile defines more than once.

    `make` resolves a duplicate by taking the LAST recipe and warning on stderr,
    which nobody reads in a 400-line Makefile: `make help` goes on listing both
    descriptions while only one of them can ever run.

    Found by this gate's own author, 2026-12-05: a new `coverage:` target for the
    CI report silently replaced the `coverage:` that runs cargo-llvm-cov. It is
    in here rather than in a gate of its own because a target that does not do
    what `make help` says is precisely this gate's subject — the local run being
    what it claims to be."""
    seen: dict[str, int] = {}
    for name in make_target_list():
        seen[name] = seen.get(name, 0) + 1
    return [
        f"the Makefile defines `{name}:` {n} times — `make` takes the last recipe "
        f"and `make help` still lists both, so one of the two never runs."
        for name, n in sorted(seen.items())
        if n > 1
    ]


def recipe(target: str) -> str:
    """The recipe lines of a target: the tab-indented block after its rule line."""
    text = MAKEFILE.read_text(encoding="utf-8")
    m = re.search(rf"^{re.escape(target)}:[^\n]*\n((?:(?:\t|[ ]{{4,}}|ifeq|ifneq|else|endif)[^\n]*\n|\n)*)", text, re.M)
    return m.group(1) if m else ""


def locally_run_scripts() -> dict[str, str]:
    """script name -> the make target whose recipe runs it."""
    found: dict[str, str] = {}
    for t in LOCAL_TARGETS:
        body = recipe(t)
        if "scripts/test_*.py" in body:
            for f in sorted(ROOT.glob("scripts/test_*.py")):
                found.setdefault(f.name, t)
        for s in re.findall(r"scripts/([A-Za-z0-9_]+\.py)", body):
            found.setdefault(s, t)
    return found


# The `make` target whose recipe is one line per gate, kept in alphabetical order.
SORTED_LIST_TARGET = "gates"


def unsorted_gate_list() -> list[str]:
    """`make gates` must name its gates in alphabetical order.

    Not a style rule. While the list GREW AT THE END, two branches that each added a
    different gate collided on that one line every time — measured three times on
    2026-12-06 (#1193, #1207 and #1206, each against PR #1211). Sorted, a new gate
    lands at its own position and all three of those merges come out clean
    (`git merge-file`, the same method used on the generated files). What sorting
    does NOT fix: two gates whose names are neighbours still collide, so this lowers
    the odds rather than removing them.

    The check lives here because this file already owns the Makefile, and it fails
    loudly rather than letting the order decay with nobody able to say when.
    """
    if SORTED_LIST_TARGET not in make_targets():
        # A missing target is another check's business (JOBS names it or it does
        # not); this one has nothing to say about a Makefile without the list.
        return []
    body = recipe(SORTED_LIST_TARGET)
    names = [
        m.group(1)
        for line in body.splitlines()
        if not line.lstrip().lstrip("@").startswith("#")
        and (m := re.search(r"scripts/([a-z0-9_]+\.py)", line))
    ]
    if not names:
        if re.search(r"scripts/[A-Za-z0-9_]*\*", body):
            # A glob does not enumerate, so it cannot have this conflict at all —
            # which is the shape `gate-tests` already uses, and the better fix where
            # the invocations are uniform.
            return []
        return [
            f"`make {SORTED_LIST_TARGET}` names no gate script and uses no glob — "
            f"this check stopped guarding anything (did the recipe's shape change?)"
        ]
    for a, b in zip(names, names[1:]):
        if a > b:
            return [
                f"`make {SORTED_LIST_TARGET}` is not in alphabetical order: {b} comes "
                f"after {a}. A gate appended at the END makes every pair of open "
                f"branches conflict on that one line — it happened three times on "
                f"2026-12-06. Put it at its own position, not at the end."
            ]
    return []


def check() -> list[str]:
    bad: list[str] = duplicate_targets()
    bad += unsorted_gate_list()
    jobs = ci_jobs()
    targets = make_targets()

    missing = [j for j in jobs if j not in JOBS]
    for j in missing:
        bad.append(
            f"ci.yml job `{j}` has no entry in JOBS of scripts/ci_coverage_gate.py — "
            f"say which `make` target runs it, or `none: <why this host cannot>`."
        )
    for j in sorted(set(JOBS) - set(jobs)):
        bad.append(f"JOBS names `{j}`, which ci.yml no longer has — remove the entry.")

    for j, how in sorted(JOBS.items()):
        if how.startswith("none:"):
            if len(how) < len("none: ") + 20:
                bad.append(f"JOBS[{j}] is `none:` with no real reason given.")
            continue
        m = re.fullmatch(r"make ([A-Za-z0-9_-]+)", how)
        if not m:
            bad.append(f"JOBS[{j}] = {how!r} is neither `make <target>` nor `none: <reason>`.")
        elif m.group(1) not in targets:
            bad.append(f"JOBS[{j}] names `make {m.group(1)}`, which the Makefile has no target for.")

    run_by = ci_scripts()
    local = locally_run_scripts()
    for s, jobs_using in sorted(run_by.items()):
        where = ", ".join(sorted(jobs_using))
        if s in local:
            if s in SCRIPTS_NOT_LOCAL:
                bad.append(
                    f"scripts/{s} is declared un-runnable in SCRIPTS_NOT_LOCAL, but "
                    f"`make {local[s]}` runs it — delete the declaration."
                )
            continue
        if s not in SCRIPTS_NOT_LOCAL:
            bad.append(
                f"CI runs scripts/{s} (job {where}) and no local target does. Add it to "
                f"a `make` target, or declare it in SCRIPTS_NOT_LOCAL with the reason."
            )
    for s, why in sorted(SCRIPTS_NOT_LOCAL.items()):
        if s not in run_by:
            bad.append(f"SCRIPTS_NOT_LOCAL names scripts/{s}, which ci.yml no longer runs — remove it.")
        elif len(why) < 20:
            bad.append(f"SCRIPTS_NOT_LOCAL[{s}] gives no real reason.")
    return bad


def report() -> None:
    jobs = ci_jobs()
    local = locally_run_scripts()
    covered = [j for j in jobs if not JOBS.get(j, "none:").startswith("none:")]
    print(f"CI jobs: {len(jobs)}    reproducible before pushing: {len(covered)}")
    print()
    by_target: dict[str, list[str]] = {}
    for j in jobs:
        how = JOBS.get(j, "(UNDECLARED)")
        by_target.setdefault(how.split(":")[0] if how.startswith("none") else how, []).append(j)
    for how in sorted(by_target):
        if how == "none":
            continue
        print(f"  {how:20s} {', '.join(by_target[how])}")
    print()
    print("  not reproducible here:")
    for j in jobs:
        how = JOBS.get(j, "")
        if how.startswith("none:"):
            print(f"    {j:18s} {how[6:].strip()}")
    print()
    print(f"  gate scripts run locally: {len(local)}    declared un-runnable: {len(SCRIPTS_NOT_LOCAL)}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--report", action="store_true", help="print the coverage picture and exit 0")
    args = ap.parse_args()
    if args.report:
        report()
        return 0
    bad = check()
    if bad:
        print("FAIL  the local run and CI have drifted:")
        for line in bad:
            print(f"  - {line}")
        return 1
    jobs = ci_jobs()
    covered = sum(1 for j in jobs if not JOBS[j].startswith("none:"))
    print(
        f"ok — every one of {len(jobs)} CI jobs is accounted for "
        f"({covered} reproducible before pushing, {len(jobs) - covered} declared not)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
