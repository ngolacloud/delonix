#!/usr/bin/env python3
"""VM image defaults gate: what the engine pulls by default must exist.

`delonix vm create dev`, with no `--disk`, pulls the official golden image the
code names (`OFFICIAL_VM_IMAGE` in `bins/delonix/src/cmd/vmimage.rs`). On
2026-12-02 that answered `DX-4402 no such image ngolacloud/delonix-vm-k8s`, and
two independent things were wrong at once:

- the official repositories had moved to `ghcr.io/ngolacloud/*` in the code and
  NOTHING had been published there — the images were still under the previous
  owner (`ghcr.io/angolardevops/*`, tags 1.34–1.36);
- the default Kubernetes version (`DEFAULT_K8S_VERSION = "1.37"`) had never been
  published anywhere, while the workflow that publishes it still defaulted to
  `1.36` — so even a run of that workflow with no arguments would not have
  produced the tag the code asks for.

A test already pinned that `OFFICIAL_VM_IMAGE` ends in `DEFAULT_K8S_VERSION`.
It is a test of the code against itself, and it stayed green throughout. What
nothing asked was whether the reference RESOLVES. This gate asks both halves:

**Consistency (always, offline).** The defaults are written in four places that
have to agree, and each check below is a disagreement that ships silently:

1. `OFFICIAL_VM_IMAGE` is the `k8s` row of `OFFICIAL_REPOS` at
   `DEFAULT_K8S_VERSION`;
2. `OFFICIAL_VM_BASE_IMAGE` is the `base` row at its `default_tag`;
3. `official_distro_base` (`FROM ubuntu:24.04` in a VMfile) pulls from the
   `base` row's repository;
4. `.github/workflows/vm-image.yml` publishes to those repositories, and its
   `k8s_version`/`ubuntu_release` defaults produce the tags the code pulls —
   a no-argument run of the publishing workflow must publish the default;
5. `.github/workflows/vm-appliances.yml` publishes to the `appliances` row.

**Presence (`--remote`, network).** Each official default reference is asked
of its registry ANONYMOUSLY — the way `delonix vm create` on a fresh host asks
it. A private package is as missing as an absent one to that user, so being
logged in must not make this pass.

Exit codes:

- **0** — consistent (and, with `--remote`, every default resolves);
- **1** — a disagreement, or a default that does not resolve;
- **3** — `--remote` could not ASK (registry unreachable, unexpected answer).
  That is not a pass: a gate that could not see what it guards is not green.

    python3 scripts/vm_image_defaults_gate.py            # consistency only
    python3 scripts/vm_image_defaults_gate.py --remote   # and presence on ghcr

The consistency half runs in `make gates` and CI on every change. The presence
half runs in the release guard (`release.yml`): a release must not ship a
binary whose first `vm create` cannot find its image. It is deliberately NOT a
per-PR check — whether a package is published is a property of the registry,
not of the diff, and making every unrelated PR red until someone publishes is a
gate that teaches people to ignore red.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

ROOT = Path(__file__).resolve().parent.parent
VMIMAGE_RS = ROOT / "bins/delonix/src/cmd/vmimage.rs"
VM_IMAGE_YML = ROOT / ".github/workflows/vm-image.yml"
VM_APPLIANCES_YML = ROOT / ".github/workflows/vm-appliances.yml"

RC_OK, RC_FINDING, RC_CANNOT_MEASURE = 0, 1, 3


@dataclass(frozen=True)
class OfficialRepo:
    key: str
    repo: str
    default_tag: str | None


@dataclass(frozen=True)
class Defaults:
    """What the engine's source says the official images are."""

    k8s_version: str
    official_vm_image: str
    official_vm_base_image: str
    repos: dict[str, OfficialRepo]
    distro_base_repo: str


@dataclass(frozen=True)
class Workflows:
    """What the publishing workflows publish when run with no arguments."""

    k8s_version: str
    k8s_image: str
    ubuntu_release: str
    base_dest_repo: str
    appliances_repo: str


class ParseError(Exception):
    """The source no longer has the shape this gate reads — fail, never guess."""


def _const(src: str, name: str) -> str:
    m = re.search(rf'const {name}: &str\s*=\s*"([^"]+)"\s*;', src)
    if not m:
        raise ParseError(f"vmimage.rs: no `const {name}: &str = \"...\"`")
    return m.group(1)


def parse_vmimage(src: str) -> Defaults:
    k8s_version = _const(src, "DEFAULT_K8S_VERSION")
    block = re.search(
        r"const OFFICIAL_REPOS: &\[OfficialRepo\] = &\[(.*?)\n\];", src, re.S
    )
    if not block:
        raise ParseError("vmimage.rs: no `OFFICIAL_REPOS` table")
    repos: dict[str, OfficialRepo] = {}
    for row in re.finditer(r"OfficialRepo \{(.*?)\n\s*\}", block.group(1), re.S):
        body = row.group(1)
        key = re.search(r'key:\s*"([^"]+)"', body)
        repo = re.search(r'repo:\s*"([^"]+)"', body)
        tag = re.search(r"default_tag:\s*(None|Some\(([^)]+)\))", body)
        if not (key and repo and tag):
            raise ParseError(f"vmimage.rs: an OFFICIAL_REPOS row I cannot read:{body}")
        default_tag = None
        if tag.group(1) != "None":
            inner = tag.group(2).strip()
            if inner.startswith('"'):
                default_tag = inner.strip('"')
            elif inner == "DEFAULT_K8S_VERSION":
                default_tag = k8s_version
            else:
                raise ParseError(f"vmimage.rs: default_tag `{inner}` is neither a literal nor DEFAULT_K8S_VERSION")
        repos[key.group(1)] = OfficialRepo(key.group(1), repo.group(1), default_tag)
    for needed in ("k8s", "base", "appliances"):
        if needed not in repos:
            raise ParseError(f"vmimage.rs: OFFICIAL_REPOS has no `{needed}` row")
    fn = re.search(r"fn official_distro_base\(.*?\n\}", src, re.S)
    if not fn:
        raise ParseError("vmimage.rs: no `fn official_distro_base`")
    # The pull source, not the local name: `format!("delonix-vm-base:{tag}")`
    # names the local copy and comes first in the function.
    src_ref = re.search(r'format!\("([^"{]*/[^"{]+):\{tag\}"\)', fn.group(0))
    if not src_ref:
        raise ParseError("vmimage.rs: official_distro_base builds its source in a shape I cannot read")
    return Defaults(
        k8s_version=k8s_version,
        official_vm_image=_const(src, "OFFICIAL_VM_IMAGE"),
        official_vm_base_image=_const(src, "OFFICIAL_VM_BASE_IMAGE"),
        repos=repos,
        distro_base_repo=src_ref.group(1),
    )


def _input_default(yml: str, name: str, path: str) -> str:
    """The `default:` of a `workflow_dispatch` input, read without a YAML parser
    (the gates run on a stock python3, which carries none)."""
    m = re.search(
        rf"^      {re.escape(name)}:\n((?:        .*\n)+)", yml, re.M
    )
    if not m:
        raise ParseError(f"{path}: no workflow_dispatch input `{name}`")
    d = re.search(r'^        default:\s*"?([^"\n]*?)"?\s*$', m.group(1), re.M)
    if not d:
        raise ParseError(f"{path}: input `{name}` has no default")
    return d.group(1)


def parse_workflows(image_yml: str, appliances_yml: str) -> Workflows:
    base = re.search(r'echo "dest_repo=([^"]+delonix-vm-base)"', image_yml)
    if not base:
        raise ParseError("vm-image.yml: no `dest_repo=…delonix-vm-base` for the base build")
    return Workflows(
        k8s_version=_input_default(image_yml, "k8s_version", "vm-image.yml"),
        k8s_image=_input_default(image_yml, "image", "vm-image.yml"),
        ubuntu_release=_input_default(image_yml, "ubuntu_release", "vm-image.yml"),
        base_dest_repo=base.group(1),
        appliances_repo=_input_default(appliances_yml, "dest_repo", "vm-appliances.yml"),
    )


def consistency(d: Defaults, w: Workflows) -> list[str]:
    """Every disagreement, all at once — fixing them one run at a time is how a
    gate gets switched off."""
    k8s, base, app = d.repos["k8s"], d.repos["base"], d.repos["appliances"]
    findings: list[str] = []

    def same(what: str, got: str, want: str) -> None:
        if got != want:
            findings.append(f"{what}: `{got}`, expected `{want}`")

    same("OFFICIAL_VM_IMAGE", d.official_vm_image, f"{k8s.repo}:{d.k8s_version}")
    same("OFFICIAL_VM_BASE_IMAGE", d.official_vm_base_image, f"{base.repo}:{base.default_tag}")
    same("official_distro_base pulls from", d.distro_base_repo, base.repo)
    same("vm-image.yml publishes the golden to", w.k8s_image, k8s.repo)
    same("vm-image.yml default k8s_version", w.k8s_version, d.k8s_version)
    same("vm-image.yml publishes the base to", w.base_dest_repo, base.repo)
    same("vm-image.yml default base tag", f"ubuntu-{w.ubuntu_release}", base.default_tag or "")
    same("vm-appliances.yml publishes to", w.appliances_repo, app.repo)
    return findings


def default_refs(d: Defaults) -> list[str]:
    """The references a no-argument pull fetches — the rows with a default."""
    return [f"{r.repo}:{r.default_tag}" for r in d.repos.values() if r.default_tag]


# ------------------------------------------------------------------- remote

MANIFEST_ACCEPT = ", ".join([
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
])

# (method, url, headers) -> (status, headers, body). Injected in the tests.
Http = Callable[[str, str, dict[str, str]], tuple[int, dict[str, str], bytes]]


def urllib_http(method: str, url: str, headers: dict[str, str]) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(url, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, {k.lower(): v for k, v in r.headers.items()}, r.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()


def _challenge(header: str) -> dict[str, str]:
    return dict(re.findall(r'(\w+)="([^"]*)"', header))


class CannotAsk(Exception):
    """The registry gave an answer that says nothing about the image."""


def resolves(ref: str, http: Http) -> bool:
    """Whether an ANONYMOUS client can fetch `ref`'s manifest. A private package
    is `False`: to the user on a fresh host it is the same as absent."""
    host, rest = ref.split("/", 1)
    path, tag = rest.rsplit(":", 1)
    url = f"https://{host}/v2/{path}/manifests/{tag}"
    headers = {"Accept": MANIFEST_ACCEPT}
    status, h, _ = http("HEAD", url, headers)
    if status == 401:
        ch = _challenge(h.get("www-authenticate", ""))
        if "realm" not in ch:
            raise CannotAsk(f"{ref}: 401 without a bearer challenge")
        scope = ch.get("scope", f"repository:{path}:pull")
        token_url = f"{ch['realm']}?service={ch.get('service', host)}&scope={scope}"
        ts, _, body = http("GET", token_url, {})
        if ts in (401, 403):
            return False  # no anonymous token for this repository: private or absent
        if ts != 200:
            raise CannotAsk(f"{ref}: token endpoint answered {ts}")
        try:
            token = json.loads(body).get("token") or json.loads(body).get("access_token")
        except ValueError:
            raise CannotAsk(f"{ref}: token endpoint answered non-JSON")
        if not token:
            raise CannotAsk(f"{ref}: token endpoint gave no token")
        status, _, _ = http("HEAD", url, {**headers, "Authorization": f"Bearer {token}"})
    if status == 200:
        return True
    if status in (401, 403, 404):
        return False
    raise CannotAsk(f"{ref}: manifest answered {status}")


def presence(refs: list[str], http: Http) -> tuple[list[str], list[str]]:
    """(missing, could-not-ask) — both lists complete, never stopping early."""
    missing, unknown = [], []
    for ref in refs:
        try:
            if not resolves(ref, http):
                missing.append(ref)
        except (CannotAsk, OSError) as e:
            unknown.append(str(e) if isinstance(e, CannotAsk) else f"{ref}: {e}")
    return missing, unknown


def main(argv: list[str] | None = None, http: Http = urllib_http) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--remote", action="store_true",
                    help="also ask the registry, anonymously, whether each default resolves")
    args = ap.parse_args(argv)
    try:
        d = parse_vmimage(VMIMAGE_RS.read_text())
        w = parse_workflows(VM_IMAGE_YML.read_text(), VM_APPLIANCES_YML.read_text())
    except ParseError as e:
        print(f"FAIL {e}")
        return RC_FINDING
    findings = consistency(d, w)
    for f in findings:
        print(f"FAIL {f}")
    if not findings:
        print(f"ok   the official VM image defaults agree (k8s {d.k8s_version}, "
              f"{len(d.repos)} repositories, 2 workflows)")
    if not args.remote:
        return RC_FINDING if findings else RC_OK
    missing, unknown = presence(default_refs(d), http)
    for ref in default_refs(d):
        if ref in missing:
            print(f"FAIL {ref} does not resolve anonymously — not published, or private")
        elif not any(u.startswith(ref) for u in unknown):
            print(f"ok   {ref} resolves anonymously")
    for u in unknown:
        print(f"???? could not ask: {u}")
    if findings or missing:
        return RC_FINDING
    return RC_CANNOT_MEASURE if unknown else RC_OK


if __name__ == "__main__":
    sys.exit(main())
