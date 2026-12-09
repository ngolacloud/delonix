#!/usr/bin/env python3
"""Reads matrix3.py's JSONL and splits it into:
  A) delonix differs from docker AND podman, which agree  -> strong candidate
  B) docker and podman already disagree with each other   -> ambiguous reference
  C) same rc everywhere but different output (listed in full only with -v)
"""
import json, sys

def first(s):
    for l in (s or "").splitlines():
        l = l.strip()
        if l:
            return l[:150]
    return ""

recs = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
verbose = "-v" in sys.argv
A, B, C = [], [], []
for r in recs:
    e = r["eng"]
    if not all(k in e for k in ("docker", "podman", "delonix")):
        continue
    d, p, x = (str(e[k]["rc"]) for k in ("docker", "podman", "delonix"))
    if d == p and x != d:
        A.append(r)
    elif d != p:
        B.append(r)
    elif first(e["delonix"]["out"]) != first(e["docker"]["out"]):
        C.append(r)

def show(r):
    e = r["eng"]
    print(f"## {r['id']}   ({r['note']})" if r["note"] else f"## {r['id']}")
    print("   $ <engine> " + " ".join(map(str, r["args"]))[:160])
    for k in ("docker", "podman", "delonix"):
        v = e[k]
        print(f"   {k:8s} rc={str(v['rc']):7s} t={v['t']:<5} out={first(v['out'])!r:.90}  err={first(v['err'])!r:.110}")

print(f"# A) delonix differs from both ({len(A)})"); [show(r) for r in A]
print(f"\n# B) docker≠podman ({len(B)})"); [show(r) for r in B]
print(f"\n# C) same rc, different output ({len(C)})")
for r in C:
    if verbose:
        show(r)
    else:
        print("   " + r["id"])
