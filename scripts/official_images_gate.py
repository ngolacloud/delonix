#!/usr/bin/env python3
"""Do the VM images this engine calls OFFICIAL actually resolve?

#1041: the rename to `ngolacloud` updated the CODE and never republished the
PACKAGES. `OFFICIAL_VM_BASE_IMAGE` is `ghcr.io/ngolacloud/delonix-vm-base:…`,
nothing is served there, so every `vm image build` takes the documented
fallback to the distro's own cloud image — honest, but it means no build has
ever received the curated base. The issue asks for exactly this gate: "A probe
that resolves OFFICIAL_VM_BASE_IMAGE against the registry would have caught the
rename the day it landed."

It needs the network, so it is NOT part of `make gates` (which must pass
offline): it runs as its own CI job.

Three answers, never two. A registry that says "not served" is a FAILURE; a
network that could not be reached is "could not ask", which is not a pass —
exit 2 says the gate did not run rather than letting a dropped connection read
as green.

    python3 scripts/official_images_gate.py
"""

from __future__ import annotations

import json
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# `const OFFICIAL_…: &str = "<registry>/<owner>/<repo>:<tag>";`
OFFICIAL = re.compile(r'const\s+(OFFICIAL_[A-Z0-9_]+)\s*:\s*&str\s*=\s*"([^"]+)"\s*;')

# The curated repositories, checked at REPOSITORY level under whatever owner the
# constants name. The constants cover base and k8s; the appliances repository is
# named in no constant at all, and it is the third of the three #1041 measured.
# Read as a fixed list on purpose: scanning the tree for `ghcr.io/…` string
# literals also finds line-wrapped comment fragments and `:${VERSION}` templates
# from the build scripts, and a gate that reports those as broken images is
# noise that teaches a reader to ignore it.
CURATED_REPOS = ("delonix-vm-base", "delonix-vm-k8s", "delonix-vm-appliances")

ACCEPT = (
    "application/vnd.oci.image.index.v1+json,"
    "application/vnd.oci.image.manifest.v1+json,"
    "application/vnd.docker.distribution.manifest.list.v2+json,"
    "application/vnd.docker.distribution.manifest.v2+json"
)
# A generic client name on purpose: this runs in CI and names nobody.
AGENT = "delonix-official-images-gate"

# Resolved, not resolved, or not asked.
OK, NO, UNKNOWN = "ok", "no", "unknown"


def constants() -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    for top in ("bins", "crates"):
        for f in sorted((ROOT / top).rglob("*.rs")):
            for m in OFFICIAL.finditer(f.read_text(encoding="utf-8", errors="replace")):
                out.append((m.group(1), m.group(2)))
    return sorted(set(out))


def owners(refs: list[tuple[str, str]]) -> list[tuple[str, str]]:
    """The `<registry>/<owner>` prefixes the constants name, in order seen."""
    seen: list[tuple[str, str]] = []
    for _, ref in refs:
        parts = ref.split("/")
        if len(parts) >= 3 and (parts[0], parts[1]) not in seen:
            seen.append((parts[0], parts[1]))
    return seen


def token(registry: str, repo: str) -> tuple[str, str | None, str]:
    """An anonymous pull token: (state, header value, why)."""
    if registry != "ghcr.io":
        return OK, None, ""
    url = f"https://{registry}/token?scope=repository:{repo}:pull&service={registry}"
    for attempt in (1, 2):
        try:
            with urllib.request.urlopen(url, timeout=20) as r:
                return OK, f"Bearer {json.load(r)['token']}", ""
        except urllib.error.HTTPError as e:
            # ghcr answers 403 here both for a package that does not exist and
            # for one that is private, and will not say which. Either way an
            # anonymous puller — which is every user — cannot have it.
            return NO, None, f"HTTP {e.code} on the pull token: not published, or not public"
        except (urllib.error.URLError, KeyError, json.JSONDecodeError, TimeoutError) as e:
            if attempt == 1:
                time.sleep(3)
                continue
            return UNKNOWN, None, f"could not reach {registry}: {e}"
    return UNKNOWN, None, "unreachable"


def ask(url: str, auth: str | None, method: str) -> tuple[str, str]:
    h = {"Accept": ACCEPT, "User-Agent": AGENT}
    if auth:
        h["Authorization"] = auth
    for attempt in (1, 2):
        req = urllib.request.Request(url, headers=h, method=method)
        try:
            with urllib.request.urlopen(req, timeout=20) as r:
                return (OK if r.status == 200 else NO), f"HTTP {r.status}"
        except urllib.error.HTTPError as e:
            return NO, f"HTTP {e.code}: the registry will not serve it anonymously"
        except (urllib.error.URLError, TimeoutError) as e:
            if attempt == 1:
                time.sleep(3)
                continue
            return UNKNOWN, f"could not reach it: {e}"
    return UNKNOWN, "unreachable"


def split(ref: str) -> tuple[str, str, str | None]:
    """`<registry>`, `<owner>/<repo>`, and the tag — `None` when none is
    written. A missing tag is NOT `latest`: none of the curated repositories
    publishes one, so inventing it would 404 on a repository that is served
    perfectly well, and the gate would report the invention as the defect."""
    registry, rest = ref.split("/", 1)
    repo, _, tag = rest.rpartition(":")
    if not tag or "/" in tag:
        return registry, rest, None
    return registry, repo, tag


def resolve_tag(ref: str) -> tuple[str, str]:
    """Is this exact `<registry>/<owner>/<repo>:<tag>` served?"""
    registry, repo, tag = split(ref)
    if tag is None:
        return resolve_repo(registry, repo)
    state, auth, why = token(registry, repo)
    if state != OK:
        return state, why
    return ask(f"https://{registry}/v2/{repo}/manifests/{tag}", auth, "HEAD")


def resolve_repo(registry: str, repo: str) -> tuple[str, str]:
    """Is the repository served at all? (its tag list)"""
    state, auth, why = token(registry, repo)
    if state != OK:
        return state, why
    return ask(f"https://{registry}/v2/{repo}/tags/list", auth, "GET")


def main() -> int:
    consts = constants()
    if not consts:
        print("FAIL  no OFFICIAL_* image constant found — did the constants move or get renamed?")
        return 1

    checks: list[tuple[str, str, tuple[str, str]]] = []
    for name, ref in consts:
        checks.append((name, ref, resolve_tag(ref)))
    for registry, owner in owners(consts):
        for repo in CURATED_REPOS:
            full = f"{owner}/{repo}"
            checks.append((f"repository {repo}", f"{registry}/{full}", resolve_repo(registry, full)))

    bad = unknown = 0
    for name, ref, (state, why) in checks:
        if state == OK:
            print(f"ok       {name}: {ref}")
        elif state == UNKNOWN:
            unknown += 1
            print(f"UNKNOWN  {name}: {ref} — {why}")
        else:
            bad += 1
            print(f"FAIL     {name}: {ref} — {why}")

    if bad:
        print(
            f"\n{bad} image(s)/repositor(ies) this engine names cannot be pulled by anyone.\n"
            "Every build that asks for one silently takes the documented FALLBACK, so the\n"
            "image shipped is not the image named (#1041). Two ways out, both decisions:\n"
            "  * publish the packages under the owner the code names, and make them PUBLIC\n"
            "    (the first push does not — it is a manual step in the package settings); or\n"
            "  * point the constants at the owner that really holds them.\n"
            "These images WERE public under this owner, verified 2026-12-05. So a red\n"
            "here is a regression, not a backlog item: either a package was flipped\n"
            "back to private, or a constant now names an owner that does not hold it."
        )
        return 1
    if unknown:
        print(
            f"\n{unknown} check(s) could not be ASKED — the registry was unreachable, which is\n"
            "not the same as an image that resolves. Exiting 2 rather than green: a dropped\n"
            "connection must not read as proof."
        )
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
