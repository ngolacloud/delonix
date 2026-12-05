#!/usr/bin/env python3
"""installer_split_gate.py — the end-user installer does not grow again.

Since 2026-12-05 there are two audiences and one file:

  install.sh       for RUNNING containers and VMs: the signed binary, rootless
                   networking, subuid/subgid, AppArmor, cgroup delegation and
                   Cloud Hypervisor (the backend the engine prefers).
  install-dev.sh   for BUILDING: the libvirt fallback, libguestfs, GPU, the CRI
                   shim, kernel tuning and tcpdump. It is a wrapper that runs
                   install.sh with `--dev`.

The line between them came from a measurement, not from taste: on an Ubuntu
24.04 that already had it, `apt-get install -y -qq libvirt-daemon-system` took
4m54s (12:15:16 -> 12:20:10 in /var/log/apt/history.log) — and that was only an
Upgrade, of a backend the engine merely FALLS BACK to. With `qemu-system-x86`
beside it, that was the largest slice of the install time of someone who was
never going to use either.

None of this is visible in a diff: setting `WITH_LIBVIRT=1` again, or moving an
expensive `pkg_install` out of its `if`, reads as an innocent line. This gate
pins the four things the split actually IS:

  1. the end-user defaults are off (and the always-on ones are on);
  2. `--dev` turns the whole developer set on;
  3. every EXPENSIVE package sits inside its flag's `if` — proved by the block's
     line range, not by the file mentioning the flag somewhere;
  4. install-dev.sh exists, runs install.sh with `--dev`, and ships in the
     release inside the SHA256SUMS that gets signed.

Run:  python3 scripts/installer_split_gate.py
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INSTALL = ROOT / "scripts" / "install.sh"
INSTALL_DEV = ROOT / "scripts" / "install-dev.sh"
RELEASE = ROOT / ".github" / "workflows" / "release.yml"

# ---------------------------------------------------------------- 1. defaults
# The value the installer STARTS with, before any flag. `ask` is PERFORMANCE's
# "ask me" sentinel (see `ask_yn` in install.sh).
END_USER_DEFAULTS = {
    # always on: this is what "run containers and VMs" needs
    "WITH_BINARY": "1",
    "WITH_VM": "1",
    "WITH_DELEGATE": "1",
    # developer-only: off by default
    "WITH_LIBVIRT": "0",
    "WITH_TUNE": "0",
    "WITH_GPU": "0",
    "WITH_NETCAPTURE": "0",
    "WITH_CRI": "0",
    "WITH_IMAGE_BUILD": "0",
    "PRODUCTION": "0",
    "PERFORMANCE": "0",
}

# ------------------------------------------------------------------- 2. --dev
# What `--dev` has to turn on. PERFORMANCE goes back to `ask`, not to 1:
# touching the CPU governor without asking still needs --performance.
DEV_SET = {
    "WITH_LIBVIRT": "1",
    "WITH_TUNE": "1",
    "WITH_GPU": "1",
    "WITH_NETCAPTURE": "1",
    "WITH_IMAGE_BUILD": "1",
    "WITH_CRI": "1",
    "PERFORMANCE": "ask",
}

# --------------------------------------------------------- 3. costly packages
# (marker in the file, flag that must guard it). The marker is the piece of the
# command that does the expensive work — not a comment about it.
COSTLY = [
    ("libvirt-daemon-system", "WITH_LIBVIRT"),
    ("qemu-system-x86", "WITH_LIBVIRT"),
    ("libvirtd.socket", "WITH_LIBVIRT"),
    ("libguestfs-tools", "WITH_IMAGE_BUILD"),
    ("nvidia-container-toolkit", "WITH_GPU"),
    ("optional_dep netcapture tcpdump", "WITH_NETCAPTURE"),
]

IF_RE = re.compile(r'^(\s*)if \[ "\$([A-Z_]+)" = 1 \]; then\s*$')


def lines(path: Path) -> list[str]:
    return path.read_text(encoding="utf-8").splitlines()


def code(line: str) -> bool:
    """A line that RUNS — not a comment and not blank."""
    s = line.strip()
    return bool(s) and not s.startswith("#")


# Lines that only PRINT. `--print-plan` names the packages each flag would
# install ("libguestfs-tools, dhclient, …"), and without this the gate read
# that `echo` as the installation itself — failing the very file that is right.
DISPLAY = re.compile(r"^\s*(echo|printf|step|stepok|skip|warn|msg|die)\b")


def installs(line: str) -> bool:
    """A line that DOES the expensive work, not one that describes it."""
    return code(line) and not DISPLAY.match(line)


def guarded_ranges(src: list[str]) -> dict[str, list[tuple[int, int]]]:
    """For each flag, the line ranges (1-based, inclusive) of the
    `if [ "$FLAG" = 1 ]; then … fi` blocks that guard it.

    A block ends at the first `fi` at the SAME indentation as its `if` — which
    is also how a reader sees it. A hand-reindented file fails here, and that
    is deliberate: this installer's indentation is its structure.
    """
    out: dict[str, list[tuple[int, int]]] = {}
    for i, line in enumerate(src):
        m = IF_RE.match(line)
        if not m:
            continue
        indent, flag = m.group(1), m.group(2)
        closing = indent + "fi"
        for j in range(i + 1, len(src)):
            if src[j].rstrip() == closing:
                out.setdefault(flag, []).append((i + 1, j + 1))
                break
    return out


def check_defaults(src: list[str]) -> list[str]:
    """The start-up values, read from the top-level assignments — the ones
    before the `while` that parses the flags, since an assignment after that
    point is a flag doing its job, not a default."""
    errs: list[str] = []
    end = next((i for i, l in enumerate(src) if l.startswith("while [ $# -gt 0 ]")), len(src))
    seen: dict[str, str] = {}
    for line in src[:end]:
        m = re.match(r"^([A-Z_]+)=(\S*)\s*$", line)
        if m:
            seen[m.group(1)] = m.group(2)
    for name, want in sorted(END_USER_DEFAULTS.items()):
        got = seen.get(name)
        if got is None:
            errs.append(f"{name} has no top-level default in install.sh (expected {name}={want})")
        elif got != want:
            errs.append(
                f"{name}={got} but the end-user install needs {name}={want}"
                " — a developer-only step must be opt-in (--dev or its own --with-* flag)"
            )
    return errs


def check_dev_flag(src: list[str]) -> list[str]:
    """The `--dev)` arm of the `case` turns the whole set on."""
    try:
        start = next(i for i, l in enumerate(src) if l.strip() == "--dev)")
    except StopIteration:
        return ["install.sh has no `--dev)` arm — install-dev.sh depends on it"]
    arm: list[str] = []
    for line in src[start + 1 :]:
        arm.append(line)
        if ";;" in line:
            break
    body = "\n".join(arm)
    errs: list[str] = []
    for name, want in sorted(DEV_SET.items()):
        if not re.search(rf"^\s*{name}={re.escape(want)}\s*$", body, re.M):
            errs.append(f"`--dev` does not set {name}={want} (it is the developer set)")
    return errs


def check_costly_guarded(src: list[str]) -> list[str]:
    ranges = guarded_ranges(src)
    errs: list[str] = []
    for marker, flag in COSTLY:
        hits = [i + 1 for i, l in enumerate(src) if marker in l and installs(l)]
        if not hits:
            errs.append(
                f"'{marker}' is gone from install.sh — if it moved, point this gate at the new"
                f" command; it is what '{flag}' exists to gate"
            )
            continue
        blocks = ranges.get(flag, [])
        if not blocks:
            errs.append(f'no `if [ "${flag}" = 1 ]; then … fi` block in install.sh to gate {marker!r}')
            continue
        for ln in hits:
            if not any(a < ln < b for a, b in blocks):
                errs.append(
                    f"install.sh:{ln} runs {marker!r} OUTSIDE the `${flag}` block"
                    f" (blocks at {blocks}) — the end-user install would pay for it"
                )
    return errs


def check_wrapper() -> list[str]:
    errs: list[str] = []
    if not INSTALL_DEV.exists():
        return ["scripts/install-dev.sh is missing — it is the developer entry point"]
    dev = INSTALL_DEV.read_text(encoding="utf-8")
    runs = [l for l in dev.splitlines() if code(l) and "install.sh" in l and "--dev" in l]
    if not runs:
        errs.append(
            "scripts/install-dev.sh never runs install.sh with `--dev` — it must be a wrapper,"
            " so the machinery (distro detection, pkg_install, signature check) lives in one file"
        )
    # A second installer duplicating the machinery is exactly what this avoids:
    # the wrapper installs no packages of its own.
    for bad in ("apt-get", "pkg_install", "dnf", "zypper", "pacman"):
        if re.search(rf"^[^#\n]*\b{re.escape(bad)}\b", dev, re.M):
            errs.append(
                f"scripts/install-dev.sh installs packages itself ({bad!r}) — it must only"
                " run install.sh --dev, or the two paths drift"
            )
    if RELEASE.exists():
        rel = RELEASE.read_text(encoding="utf-8")
        if "install-dev.sh" not in rel:
            errs.append(".github/workflows/release.yml does not publish install-dev.sh")
        else:
            sums = [l for l in rel.splitlines() if "sha256sum" in l and "SHA256SUMS" in l]
            if sums and not any("install-dev.sh" in l for l in sums):
                errs.append(
                    "install-dev.sh is published but is NOT in the SHA256SUMS line — the file"
                    " would ship outside the signature"
                )
    return errs


CHECKS = (
    ("end-user defaults", check_defaults),
    ("--dev set", check_dev_flag),
    ("costly packages gated", check_costly_guarded),
)


def main() -> int:
    if not INSTALL.exists():
        print("FAIL installer_split: scripts/install.sh is missing", file=sys.stderr)
        return 1
    src = lines(INSTALL)
    failures: list[str] = []
    for name, fn in CHECKS:
        errs = fn(src)
        print(f"{'FAIL' if errs else 'ok  '} installer_split: {name}")
        failures += errs
    errs = check_wrapper()
    print(f"{'FAIL' if errs else 'ok  '} installer_split: install-dev.sh wrapper")
    failures += errs

    if failures:
        print(f"\ninstaller_split_gate: {len(failures)} problem(s)", file=sys.stderr)
        for e in failures:
            print(f"  - {e}", file=sys.stderr)
        print(
            "\nThe end-user installer is for RUNNING containers and VMs. Anything that builds,"
            "\ndiagnoses or tunes belongs behind --dev / --with-* (see install-dev.sh).",
            file=sys.stderr,
        )
        return 1
    print("\ninstaller_split_gate: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
