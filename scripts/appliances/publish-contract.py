#!/usr/bin/env python3
"""Puts each recipe's run contract on the appliance tag already published.

ADR-0145 C3, with B1 as amended by ADR-0147: the contract a recipe declares
in `contract:` (images/<name>/vm.yaml) goes on the manifest of the tag that is
already published, as `io.delonix.appliance.<key>` annotations. The new
manifest names the same blobs, so nothing is uploaded again. It is pushed to
the SAME tag, and the digest it replaces is deleted afterwards.

Three steps, each a separate run:

  publish-contract.py                       # dry run: what would change
  publish-contract.py --apply PLAN.json     # push, and record the old digests
  publish-contract.py --delete-old PLAN.json

The dry run reads anonymously and writes nothing. It prints, per tag, the keys
that change and the digest the new manifest will have, which is computed from
its bytes before anything is pushed. `--apply` pushes exactly those bytes,
then reads the tag back and fails unless it names that digest. `--delete-old`
deletes a recorded old digest only when the tag names the new one.

Only `io.delonix.appliance.*` keys change. Every other annotation stays as it
is. A layered image is published under an OCI index (ADR-0126 D4): the keys go
on the manifest the index names, which is what `vm image pull` and
`vm image ls-remote` read, and the index is rewritten to name the new one.

Credentials, for `--apply` and `--delete-old` only: `GHCR_USER` and
`GHCR_TOKEN`, or the active `gh` account and `gh auth token`. The token needs
`write:packages`, and `delete:packages` for the last step.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

import yaml

PREFIX = "io.delonix.appliance."
# The manifest key of each contract field (snake_case in vm.yaml).
KEYS = [
    ("product", "product"),
    ("version", "version"),
    ("title", "title"),
    ("ports", "ports"),
    ("ready", "ready"),
    ("ready_timeout", "ready-timeout"),
    ("login", "login"),
    ("management", "management"),
    ("min_disk", "min-disk"),
]
INDEX = "application/vnd.oci.image.index.v1+json"
MANIFEST = "application/vnd.oci.image.manifest.v1+json"
ACCEPT = f"{INDEX}, {MANIFEST}"
VAR = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}")


def expand(text):
    """`${NAME}` and `${NAME:-default}`, as `vm image build` expands them."""

    def one(m):
        if m.group(1) in os.environ:
            return os.environ[m.group(1)]
        if m.group(2) is not None:
            return m.group(2)
        sys.exit(f"{m.group(0)}: not set and no default")

    return VAR.sub(one, text)


def expand_values(v):
    """Every string value, after the parse, as `vmspec::expand_value` does:
    a `${…}` in a comment is never expanded."""
    if isinstance(v, str):
        return expand(v)
    if isinstance(v, list):
        return [expand_values(x) for x in v]
    if isinstance(v, dict):
        return {k: expand_values(x) for k, x in v.items()}
    return v


def contracts(images_dir):
    """`{tag: {annotation: value}}` for every recipe that declares a contract."""
    out = {}
    for f in sorted(Path(images_dir).glob("*/vm.yaml")):
        spec = expand_values(yaml.safe_load(f.read_text()))
        for name, img in (spec.get("images") or {}).items():
            c = img.get("contract")
            if not c:
                continue
            unknown = set(c) - {k for k, _ in KEYS}
            if unknown:
                sys.exit(f"{f} / {name}: unknown contract keys {sorted(unknown)}")
            tag = img.get("tag")
            if not tag:
                sys.exit(f"{f} / {name}: a contract and no tag")
            out[str(tag)] = {PREFIX + a: str(c[k]) for k, a in KEYS if k in c}
    return out


class Registry:
    def __init__(self, repo, auth=None):
        self.host, self.path = repo.split("/", 1)
        self.auth = auth
        self.token = None
        # A registry on this machine (a rehearsal against `registry:2`):
        # plain HTTP and no token, as `DELONIX_INSECURE_REGISTRIES` allows.
        self.local = self.host.split(":")[0] in ("127.0.0.1", "localhost")

    def _token(self, push):
        scope = f"repository:{self.path}:{'pull,push' if push else 'pull'}"
        url = f"https://{self.host}/token?scope={urllib.parse.quote(scope)}"
        req = urllib.request.Request(url)
        if self.auth:
            raw = base64.b64encode(f"{self.auth[0]}:{self.auth[1]}".encode()).decode()
            req.add_header("Authorization", f"Basic {raw}")
        with urllib.request.urlopen(req) as r:
            return json.load(r)["token"]

    def _req(self, method, ref, body=None, ctype=None, push=False):
        scheme = "http" if self.local else "https"
        url = f"{scheme}://{self.host}/v2/{self.path}/manifests/{ref}"
        req = urllib.request.Request(url, data=body, method=method)
        if not self.local:
            if self.token is None or push:
                self.token = self._token(push)
            req.add_header("Authorization", f"Bearer {self.token}")
        if ctype:
            req.add_header("Content-Type", ctype)
        else:
            req.add_header("Accept", ACCEPT)
        return urllib.request.urlopen(req)

    def get(self, ref):
        """`(digest, bytes, object)`, the digest checked against the bytes."""
        with self._req("GET", ref) as r:
            raw = r.read()
            served = r.headers.get("Docker-Content-Digest")
        digest = "sha256:" + hashlib.sha256(raw).hexdigest()
        if served and served != digest:
            sys.exit(f"{ref}: the registry says {served}, the bytes are {digest}")
        return digest, raw, json.loads(raw)

    def put(self, ref, raw, ctype):
        with self._req("PUT", ref, body=raw, ctype=ctype, push=True) as r:
            return r.headers.get("Docker-Content-Digest")


def canonical(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode()


def digest_of(raw):
    return "sha256:" + hashlib.sha256(raw).hexdigest()


def with_contract(annotations, wanted):
    """Every annotation outside the contract kept, the contract replaced."""
    kept = {k: v for k, v in (annotations or {}).items() if not k.startswith(PREFIX)}
    kept.update(wanted)
    return dict(sorted(kept.items()))


def plan_one(reg, tag, wanted):
    top_digest, _, top = reg.get(tag)
    step = {"tag": tag, "old": top_digest}
    if top.get("mediaType") == INDEX:
        entries = top.get("manifests") or []
        if len(entries) != 1:
            sys.exit(f"{tag}: the index names {len(entries)} manifests, expected 1")
        child_digest, _, child = reg.get(entries[0]["digest"])
        before = child.get("annotations") or {}
        child["annotations"] = with_contract(before, wanted)
        child_raw = canonical(child)
        new_entry = dict(entries[0], digest=digest_of(child_raw), size=len(child_raw))
        top["manifests"] = [new_entry]
        top_raw = canonical(top)
        step.update(
            kind="index",
            old_child=child_digest,
            child=child_raw.decode(),
            child_digest=new_entry["digest"],
        )
    else:
        before = top.get("annotations") or {}
        top["annotations"] = with_contract(before, wanted)
        top_raw = canonical(top)
        step.update(kind="manifest")
    after = with_contract(before, wanted)
    step["new"] = digest_of(top_raw)
    step["top"] = top_raw.decode()
    step["changes"] = sorted(
        [f"+ {k}={after[k]}" for k in after if k not in before]
        + [f"~ {k}={before[k]} -> {after[k]}" for k in after if k in before and before[k] != after[k]]
        + [f"- {k}={before[k]}" for k in before if k not in after]
    )
    return step


def credentials():
    user = os.environ.get("GHCR_USER")
    token = os.environ.get("GHCR_TOKEN")
    if not (user and token):
        user = subprocess.run(
            ["gh", "api", "/user", "--jq", ".login"], capture_output=True, text=True, check=True
        ).stdout.strip()
        token = subprocess.run(
            ["gh", "auth", "token"], capture_output=True, text=True, check=True
        ).stdout.strip()
    return user, token


def apply(reg, plan):
    for s in plan["steps"]:
        if s["new"] == s["old"]:
            print(f"{s['tag']}: unchanged")
            continue
        current, _, _ = reg.get(s["tag"])
        if current != s["old"]:
            sys.exit(f"{s['tag']}: names {current}, the plan was made against {s['old']}: run the dry run again")
        if s["kind"] == "index":
            reg.put(s["child_digest"], s["child"].encode(), MANIFEST)
            reg.put(s["tag"], s["top"].encode(), INDEX)
        else:
            reg.put(s["tag"], s["top"].encode(), MANIFEST)
        got, _, _ = reg.get(s["tag"])
        if got != s["new"]:
            sys.exit(f"{s['tag']}: pushed {s['new']}, the tag names {got}")
        print(f"{s['tag']}: {s['old']} -> {s['new']}")


def delete_old(reg, plan, org, package):
    """Deletes each old digest the plan replaced, once its tag names the new."""
    versions = json.loads(
        subprocess.run(
            ["gh", "api", "--paginate", f"/orgs/{org}/packages/container/{package}/versions"],
            capture_output=True, text=True, check=True,
        ).stdout.replace("][", ",")
    )
    by_digest = {v["name"]: v for v in versions}
    for s in plan["steps"]:
        if s["new"] == s["old"]:
            continue
        current, _, _ = reg.get(s["tag"])
        if current != s["new"]:
            sys.exit(f"{s['tag']}: names {current}, not the new {s['new']}: nothing deleted")
        for old in [s["old"]] + ([s["old_child"]] if s["kind"] == "index" else []):
            v = by_digest.get(old)
            if v is None:
                print(f"{s['tag']}: {old} is not a version of the package (already gone)")
                continue
            tags = v.get("metadata", {}).get("container", {}).get("tags", [])
            if tags:
                sys.exit(f"{s['tag']}: {old} still carries the tags {tags}: not deleted")
            subprocess.run(
                ["gh", "api", "-X", "DELETE", f"/orgs/{org}/packages/container/{package}/versions/{v['id']}"],
                check=True, capture_output=True,
            )
            print(f"{s['tag']}: deleted {old}")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--repo", default="ghcr.io/ngolacloud/delonix-vm-appliances")
    ap.add_argument("--images", default=str(Path(__file__).resolve().parents[2] / "images"))
    ap.add_argument("--plan", help="where the dry run writes its plan (JSON)")
    ap.add_argument("--apply", metavar="PLAN", help="push what PLAN says")
    ap.add_argument("--delete-old", metavar="PLAN", help="delete the digests PLAN replaced")
    a = ap.parse_args()

    if a.apply or a.delete_old:
        reg = Registry(a.repo)
        if not reg.local:
            reg = Registry(a.repo, credentials())
        plan = json.loads(Path(a.apply or a.delete_old).read_text())
        if plan["repo"] != a.repo:
            sys.exit(f"the plan is for {plan['repo']}, not {a.repo}")
        if a.apply:
            apply(reg, plan)
        else:
            org, package = a.repo.split("/")[1], a.repo.split("/", 2)[2]
            delete_old(reg, plan, org, package)
        return

    reg = Registry(a.repo)
    steps = []
    for tag, wanted in contracts(a.images).items():
        try:
            steps.append(plan_one(reg, tag, wanted))
        except urllib.error.HTTPError as e:
            if e.code == 404:
                print(f"{tag}: not published, skipped")
                continue
            raise
    for s in steps:
        print(f"{s['tag']} ({s['kind']})")
        print(f"  old {s['old']}")
        print(f"  new {s['new']}" + ("  (unchanged)" if s["new"] == s["old"] else ""))
        for c in s["changes"]:
            print(f"    {c}")
    if a.plan:
        Path(a.plan).write_text(json.dumps({"repo": a.repo, "steps": steps}, indent=1))
        print(f"plan: {a.plan}")


if __name__ == "__main__":
    main()
