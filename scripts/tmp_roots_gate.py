#!/usr/bin/env python3
"""What the test suite leaves in the temp dir — a ratchet, both ways.

`network_alloc_race.rs` created `$TMPDIR/delonix-net-race-<pid>` once per test
process and never removed it: ~2400 runs left ~2400 directories (#567). Its
sibling `netdef_naming.rs` had been given a sweep for the SAME leak a day after
both were written (2026-08-15), and the fix never reached the file next door.
Nothing failed in either case, because nothing looked at the temp dir after the
tests. This does.

CI runs `cargo test --workspace` with `TMPDIR` pointing at an EMPTY directory,
so everything in it afterwards was left by the tests. Names are normalized
(every run of digits becomes `N`: pids, thread ids, timestamps), so the same
leak has the same name on every run, and compared with
`scripts/tmp_roots_baseline.json`:

- a name that is not in the baseline FAILS: a test started leaking (or a fixed
  one, like `delonix-net-race-N`, came back);
- a name that leaves MORE entries than the baseline allows FAILS;
- a name in the baseline that no longer appears, or leaves fewer, FAILS too:
  someone fixed a leak and must lower the baseline in the same commit
  (`--update`). Counted with `<=`, the debt would read green forever.

The baseline is what the HOSTED runner leaves, and a test's leak can depend on
the host: `uma_imagem_em_uso_por_uma_vm_e_detectada_pelo_disco` used to return
early when `qemu-img` was missing and skip its cleanup, so the runner left one
entry a workstation with `qemu-img` did not (measured 2026-09-28: 30 on the
runner, 29 locally, the other 29 identical). Compare a local run with `--list`,
not against the baseline.

The debt was paid the same day: every one of those tests now holds its temp dir
in a guard that removes it on `Drop` (`tempfile::TempDir`, or the lease of
`network_alloc_race.rs` for a root shared by a whole test binary), so the
baseline is EMPTY and any entry at all is a new leak.

The TMPDIR is not `/tmp`. A Unix socket's `sun_path` is 108 bytes, so a test
that binds one puts it under `/tmp` itself, where the TMPDIR census never
looks: the two gRPC tests used a pid-named `/tmp/dlx-*-t<pid>.sock` removed
only on their last line, so a failed assert left it behind (provoked and
measured 2026-09-28). `/tmp` on the runner is not empty, so it is judged with
`--before`, a listing taken just before `cargo test` (one name per line, as
`ls -A` prints it): an entry that was already there by its exact name is not
the tests', and every other one is judged like the TMPDIR, against the same
empty baseline.

Not everything that appears in `/tmp` during a run belongs to the tests. systemd
creates `/tmp/systemd-private-<machine-id>-<unit>-<random>` for any unit with
`PrivateTmp=`, and it does so WHILE the job runs — so `--before`, which excludes
an entry by its exact name, can never cover it: the random suffix did not exist
when the listing was taken. Measured 2026-12-14 on a hosted runner: a PR adding
nothing but one markdown file failed with «new leak:
systemd-private-N...-systemd-timedated.service-pvNBWd», because
`systemd-timedated.service` happened to start mid-job. The same run of the same
tree passed on the PR next door, whose runner did not start it. So these names
are judged as NOT OURS (`NOT_OURS` below) rather than as a leak — and the count
of what was ignored is PRINTED, because a silent exclusion is how a real leak
hides behind a tolerated name.

    python3 scripts/tmp_roots_gate.py --dir "$TMPDIR"            # judge
    python3 scripts/tmp_roots_gate.py --dir "$TMPDIR" --list     # show only
    python3 scripts/tmp_roots_gate.py --dir "$TMPDIR" --update   # lower it
    ls -A /tmp > before.txt; cargo test …
    python3 scripts/tmp_roots_gate.py --dir /tmp --before before.txt
"""
import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

BASELINE = Path(__file__).resolve().parent / "tmp_roots_baseline.json"

# Entries created by the SYSTEM during a run, which no test can be blamed for and
# no `--before` listing can exclude (see the module docstring). Matched on the raw
# name, before `normalize`, so the pattern reads like what systemd actually writes.
NOT_OURS = (re.compile(r"^systemd-private-"),)


def not_ours(name: str) -> bool:
    return any(p.search(name) for p in NOT_OURS)


def normalize(name: str) -> str:
    return re.sub(r"\d+", "N", name)


def census(entries) -> Counter:
    return Counter(normalize(e) for e in entries)


def judge(found: Counter, allowed: Counter) -> list:
    """Every line is one reason to fail; an empty list passes."""
    problems = []
    for name in sorted(set(found) | set(allowed)):
        f, a = found.get(name, 0), allowed.get(name, 0)
        if a == 0:
            problems.append(f"new leak: {name} ({f} left) — a test no longer cleans up after itself")
        elif f > a:
            problems.append(f"more of a known leak: {name} ({f} left, baseline {a})")
        elif f < a:
            problems.append(
                f"fixed or reduced: {name} ({f} left, baseline {a}) — lower the baseline "
                "with --update in the same commit"
            )
    return problems


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--dir", required=True, help="the TMPDIR the tests ran with")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--list", action="store_true")
    mode.add_argument("--update", action="store_true")
    ap.add_argument("--baseline", default=str(BASELINE))
    ap.add_argument(
        "--before",
        help="a listing of --dir taken before the tests (one name per line); "
        "those exact names are not counted",
    )
    args = ap.parse_args(argv)
    if args.before and args.update:
        # The baseline is the TMPDIR's; what a shared /tmp holds does not write it.
        ap.error("--update does not take --before")

    d = Path(args.dir)
    if not d.is_dir():
        # A missing dir would read as "nothing leaked": a green that measured nothing.
        print(f"FAIL  {d} is not a directory — the tests did not run with this TMPDIR", file=sys.stderr)
        return 2
    already = set()
    if args.before:
        b = Path(args.before)
        if not b.is_file():
            # Without the listing, everything in a shared /tmp would be judged,
            # or, worse, the step that wrote it did not run at all.
            print(f"FAIL  {b} is not a file — no listing of {d} from before the tests", file=sys.stderr)
            return 2
        already = {line for line in b.read_text().splitlines() if line}
    names = [p.name for p in d.iterdir() if p.name not in already]
    ignored = [n for n in names if not_ours(n)]
    found = census(n for n in names if not not_ours(n))

    for name, n in sorted(census(ignored).items()):
        print(f"{n:4}  {name}  (not ours — the system's, not a test's)")
    for name, n in sorted(found.items()):
        print(f"{n:4}  {name}")
    print(f"{sum(found.values()):4}  total")
    if args.list:
        return 0

    base = Path(args.baseline)
    if args.update:
        base.write_text(json.dumps(dict(sorted(found.items())), indent=2) + "\n")
        print(f"baseline written: {base}")
        return 0

    allowed = Counter(json.loads(base.read_text()))
    problems = judge(found, allowed)
    for p in problems:
        print(f"FAIL  {p}", file=sys.stderr)
    if not problems:
        print(f"ok    the tests left exactly the known debt ({sum(allowed.values())})")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
