#!/usr/bin/env python3
"""`delonix image scan` against trivy and grype, on the same images, pinned by digest.

THE DEFECT THIS EXISTS FOR. Until 2026-12-10 `image scan alpine` answered
"✔ no known vulnerabilities" where trivy and grype found 28: the database came
from a frozen OSV export that held nothing for Alpine 3.24, and nothing compared
the scanner with anyone else. The fix (#1338/#1341) and the risk report (#1348)
were measured against trivy and grype by hand. This script is that measurement,
repeatable: it runs the three scanners on each image of
`tests/scan-parity/images.json` and FAILS when delonix

- cannot vouch for an image (`uncovered`: no data for its release, frozen feed);
- misses a fixable vulnerability that BOTH trivy and grype report (a false
  negative two independent databases agree on);
- reports a fixable vulnerability that NEITHER reports (a likely false positive);
- rates severities differently from grype in more than 5% of the CVEs both find
  (grype follows the same rule as delonix: the distribution's rating, else the
  CVSS the record carries; trivy prefers Red Hat's and Ubuntu's own ratings,
  so its agreement is reported, not judged);
- disagrees with grype on which CVEs CISA lists as exploited (KEV), or on an
  EPSS probability by more than 5 points.

Only OS packages are compared (dpkg/apk): delonix does not read language
packages (pip, npm, …) yet, and the others do. Unfixed vulnerabilities are
reported, not judged: the three tools disagree on Debian's `<no-dsa>` and
`<ignored>` statuses by design. A difference that is understood goes to the
`known` list of the image file, each with its reason; anything else fails.

The databases are each tool's own and are not synced here: run
`delonix image scan --update` first (trivy and grype update theirs). Their
dates are printed, because two databases a week apart disagree legitimately.

    python3 scripts/scan_parity.py                       # every image
    python3 scripts/scan_parity.py --image debian-12.0   # one
    python3 scripts/scan_parity.py --keep /tmp/parity    # also write each tool's JSON
    python3 scripts/scan_parity.py --from /tmp/parity    # judge saved JSON, run nothing

The delonix binary is `--delonix`, else `$DELONIX_BIN`, else `target/debug/delonix`,
else `delonix` on PATH. stdlib only.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
IMAGES = ROOT / "tests" / "scan-parity" / "images.json"

# Thresholds. Each is the smallest that the measured, explained differences of
# 2026-12-10 pass under; raising one is a decision, written in the commit.
SEVERITY_AGREEMENT_MIN = 0.95
EPSS_MAX_DELTA = 0.05

OS_TYPES_GRYPE = {"deb", "apk", "rpm"}
SEVERITIES = {"critical", "high", "medium", "low", "unknown"}


# ---------------------------------------------------------------------------
# Reading each tool's JSON into one shape: {(cve, package): Finding}
# ---------------------------------------------------------------------------


@dataclass
class Finding:
    cve: str
    package: str
    fixed: bool
    severity: str  # one of SEVERITIES
    kev: bool = False
    epss: float | None = None


def _sev(s: str | None) -> str:
    s = (s or "unknown").lower()
    # Debian's "unimportant" is grype's Negligible and delonix's Low.
    return {"negligible": "low"}.get(s, s if s in SEVERITIES else "unknown")


def read_delonix(doc: dict) -> tuple[dict, dict]:
    """(findings, meta) from `delonix image scan -o json`."""
    out = {}
    for v in doc.get("vulnerabilities", []):
        f = Finding(
            cve=v["id"],
            package=v["package"],
            fixed=v.get("fixed") is not None,
            severity=_sev(v.get("severity")),
            kev=v.get("kev") is not None,
            epss=(v.get("epss") or {}).get("probability"),
        )
        out[(f.cve, f.package)] = f
    meta = {k: doc.get(k) for k in ("release", "uncovered", "kev_catalogue", "epss_scores")}
    return out, meta


def read_trivy(doc: dict) -> dict:
    """OS-package findings of `trivy image -f json`."""
    out = {}
    for r in doc.get("Results") or []:
        if r.get("Class") != "os-pkgs":
            continue
        for v in r.get("Vulnerabilities") or []:
            f = Finding(
                cve=v["VulnerabilityID"],
                package=v["PkgName"],
                fixed=bool(v.get("FixedVersion")),
                severity=_sev(v.get("Severity")),
            )
            out[(f.cve, f.package)] = f
    return out


def _grype_cve(m: dict) -> str:
    """grype names a Debian finding by the CVE or by its DSA/DLA; prefer the CVE."""
    v = m["vulnerability"]
    if v["id"].startswith("CVE-"):
        return v["id"]
    for r in m.get("relatedVulnerabilities") or []:
        if r["id"].startswith("CVE-"):
            return r["id"]
    return v["id"]


def read_grype(doc: dict) -> dict:
    """OS-package findings of `grype -o json`, with its KEV and EPSS."""
    out = {}
    for m in doc.get("matches") or []:
        if m["artifact"].get("type") not in OS_TYPES_GRYPE:
            continue
        v = m["vulnerability"]
        related = m.get("relatedVulnerabilities") or []
        epss = [e.get("epss") for x in [v, *related] for e in (x.get("epss") or [])]
        f = Finding(
            cve=_grype_cve(m),
            package=m["artifact"]["name"],
            fixed=(v.get("fix") or {}).get("state") == "fixed",
            severity=_sev(v.get("severity")),
            kev=any(x.get("knownExploited") for x in [v, *related]),
            epss=next((e for e in epss if e is not None), None),
        )
        # A DSA and its CVE land on the same key; keep the one that says more.
        prev = out.get((f.cve, f.package))
        if prev is None or (f.fixed and not prev.fixed):
            out[(f.cve, f.package)] = f
    return out


# ---------------------------------------------------------------------------
# Judging
# ---------------------------------------------------------------------------


@dataclass
class Check:
    name: str
    ok: bool
    summary: str
    details: list[str] = field(default_factory=list)


def _known(known: list[dict], check: str) -> set[tuple[str, str]]:
    return {(k["id"], k.get("package", "*")) for k in known if k["check"] == check}


def _is_known(key: tuple[str, str], known: set[tuple[str, str]]) -> bool:
    return key in known or (key[0], "*") in known


def judge(dx: dict, meta: dict, tv: dict, gr: dict, known: list[dict]) -> list[Check]:
    checks = []

    why = meta.get("uncovered")
    checks.append(
        Check(
            "coverage",
            why is None,
            f"delonix covers {meta.get('release')}" if why is None else f"delonix cannot vouch: {why}",
        )
    )

    fix = lambda d: {k for k, f in d.items() if f.fixed}  # noqa: E731
    dfix, tfix, gfix = fix(dx), fix(tv), fix(gr)

    missed = sorted(k for k in (tfix & gfix) - dfix if not _is_known(k, _known(known, "missed")))
    checks.append(
        Check(
            "missed",
            not missed,
            f"{len(missed)} fixable found by trivy AND grype, not by delonix "
            f"(delonix {len(dfix)}, trivy {len(tfix)}, grype {len(gfix)}, all three {len(dfix & tfix & gfix)})",
            [f"{c} {p}" for c, p in missed],
        )
    )

    extra = sorted(k for k in dfix - tfix - gfix if not _is_known(k, _known(known, "extra")))
    checks.append(
        Check(
            "extra",
            not extra,
            f"{len(extra)} fixable found by delonix only",
            [f"{c} {p}" for c, p in extra],
        )
    )

    # Severity, KEV and EPSS are per CVE. A CVE in several packages is folded
    # over ALL of them — keeping one would let a KEV or an EPSS carried by the
    # other package pass unseen (a mutation on libsystemd0/libudev1 proved it).
    rank = ["unknown", "low", "medium", "high", "critical"]

    def per_cve(d: dict) -> dict:
        out: dict[str, Finding] = {}
        for f in d.values():
            o = out.get(f.cve)
            if o is None:
                out[f.cve] = Finding(f.cve, "*", f.fixed, f.severity, f.kev, f.epss)
                continue
            o.fixed |= f.fixed
            o.kev |= f.kev
            if rank.index(f.severity) > rank.index(o.severity):
                o.severity = f.severity
            if f.epss is not None and (o.epss is None or f.epss > o.epss):
                o.epss = f.epss
        return out

    dcve, tcve, gcve = per_cve(dx), per_cve(tv), per_cve(gr)
    both = sorted(set(dcve) & set(gcve))
    differ = [c for c in both if dcve[c].severity != gcve[c].severity]
    differ = [c for c in differ if not _is_known((c, "*"), _known(known, "severity"))]
    agree = 1 - len(differ) / len(both) if both else 1.0
    checks.append(
        Check(
            "severity",
            agree >= SEVERITY_AGREEMENT_MIN,
            f"{len(both) - len(differ)}/{len(both)} CVEs rated as grype rates them "
            f"({agree:.1%}, minimum {SEVERITY_AGREEMENT_MIN:.0%})",
            [f"{c} delonix {dcve[c].severity}, grype {gcve[c].severity}" for c in differ],
        )
    )
    tboth = set(dcve) & set(tcve)
    tsame = sum(dcve[c].severity == tcve[c].severity for c in tboth)
    checks.append(
        Check(
            "severity-trivy",
            True,
            f"{tsame}/{len(tboth)} rated as trivy rates them (reported, not judged: "
            "trivy prefers Red Hat's and Ubuntu's ratings)",
        )
    )

    kev_d = {c for c in both if dcve[c].kev}
    kev_g = {c for c in both if gcve[c].kev}
    kev_diff = sorted((kev_d ^ kev_g) - {k[0] for k in _known(known, "kev")})
    checks.append(
        Check(
            "kev",
            not kev_diff,
            f"exploited (CISA KEV): delonix {len(kev_d)}, grype {len(kev_g)}",
            [f"{c} delonix {'yes' if c in kev_d else 'no'}, grype {'yes' if c in kev_g else 'no'}" for c in kev_diff],
        )
    )

    scored = [c for c in both if dcve[c].epss is not None and gcve[c].epss is not None]
    far = sorted(
        (c for c in scored if abs(dcve[c].epss - gcve[c].epss) > EPSS_MAX_DELTA),
        key=lambda c: -abs(dcve[c].epss - gcve[c].epss),
    )
    unscored = [c for c in both if (dcve[c].epss is None) != (gcve[c].epss is None)]
    checks.append(
        Check(
            "epss",
            not far,
            f"{len(scored) - len(far)}/{len(scored)} EPSS within {EPSS_MAX_DELTA:.0%} of grype's"
            + (f"; {len(unscored)} scored by one tool only" if unscored else ""),
            [f"{c} delonix {dcve[c].epss:.3f}, grype {gcve[c].epss:.3f}" for c in far],
        )
    )

    unfix = lambda d: {k for k, f in d.items() if not f.fixed}  # noqa: E731
    checks.append(
        Check(
            "unfixed",
            True,
            f"no fix yet (reported, not judged): delonix {len(unfix(dx))}, "
            f"trivy {len(unfix(tv))}, grype {len(unfix(gr))}",
        )
    )
    return checks


# ---------------------------------------------------------------------------
# Running the tools
# ---------------------------------------------------------------------------


def delonix_bin(arg: str | None) -> str:
    for c in (arg, os.environ.get("DELONIX_BIN"), str(ROOT / "target" / "debug" / "delonix")):
        if c and Path(c).is_file():
            return c
    found = shutil.which("delonix")
    if not found:
        sys.exit("scan_parity: no delonix binary — build it or pass --delonix")
    return found


def run_json(cmd: list[str], timeout: int = 1800) -> dict:
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if p.returncode != 0 or not p.stdout.strip():
        tail = "\n".join(p.stderr.strip().splitlines()[-5:])
        raise RuntimeError(f"{' '.join(cmd)} → rc={p.returncode}\n{tail}")
    return json.loads(p.stdout)


def scan_all(ref: str, dx_bin: str) -> tuple[dict, dict, dict]:
    platform = "linux/amd64"
    dx = run_json([dx_bin, "image", "scan", ref, "-o", "json"])
    tv = run_json(
        ["trivy", "image", "--quiet", "--format", "json", "--scanners", "vuln",
         "--pkg-types", "os", "--platform", platform, ref]
    )
    gr = run_json(["grype", f"registry:{ref}", "-o", "json", "--platform", platform])
    return dx, tv, gr


def db_dates() -> list[str]:
    """Each tool's database date, for the record. Informational: a tool that
    cannot say (`grype db status` hung once for over a minute, 2026-12-10)
    gets a `?`, never a failed run."""
    out = []
    probes = [
        ("trivy", ["trivy", "version", "--format", "json"],
         lambda d: (d.get("VulnerabilityDB") or {}).get("UpdatedAt")),
        ("grype", ["grype", "db", "status", "-o", "json"], lambda d: d.get("built")),
    ]
    for tool, cmd, pick in probes:
        try:
            out.append(f"{tool} DB {str(pick(run_json(cmd, 30)) or '?')[:10]}")
        except (RuntimeError, OSError, json.JSONDecodeError, subprocess.TimeoutExpired):
            out.append(f"{tool} DB ?")
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--image", action="append", help="only this image (its `name` in images.json)")
    ap.add_argument("--delonix", help="the delonix binary")
    ap.add_argument("--keep", type=Path, help="write each tool's JSON here")
    ap.add_argument("--from", dest="saved", type=Path, help="judge the JSON saved by --keep; run nothing")
    ap.add_argument("--images", type=Path, default=IMAGES, help=argparse.SUPPRESS)
    a = ap.parse_args()

    spec = json.loads(a.images.read_text())
    images = [i for i in spec["images"] if not a.image or i["name"] in a.image]
    if not images:
        sys.exit(f"scan_parity: no image named {a.image} in {a.images}")

    if not a.saved:
        for tool in ("trivy", "grype"):
            if not shutil.which(tool):
                sys.exit(f"scan_parity: `{tool}` is not on PATH")
        dx_bin = delonix_bin(a.delonix)
        print(f"delonix {dx_bin} · " + " · ".join(db_dates()))

    failed = 0
    for img in images:
        name, ref = img["name"], img["ref"]
        try:
            if a.saved:
                docs = [json.loads((a.saved / f"{name}.{t}.json").read_text()) for t in ("delonix", "trivy", "grype")]
            else:
                docs = scan_all(ref, dx_bin)
                if a.keep:
                    a.keep.mkdir(parents=True, exist_ok=True)
                    for t, d in zip(("delonix", "trivy", "grype"), docs):
                        (a.keep / f"{name}.{t}.json").write_text(json.dumps(d))
        except (RuntimeError, OSError, json.JSONDecodeError, subprocess.TimeoutExpired) as e:
            print(f"\n{name}: ERROR {e}")
            failed += 1
            continue
        dx, meta = read_delonix(docs[0])
        checks = judge(dx, meta, read_trivy(docs[1]), read_grype(docs[2]), img.get("known", []))
        bad = [c for c in checks if not c.ok]
        failed += bool(bad)
        print(f"\n{name} ({ref}) — {'FAIL' if bad else 'ok'}")
        if meta.get("kev_catalogue") or meta.get("epss_scores"):
            print(f"  delonix KEV {meta.get('kev_catalogue')} · EPSS {meta.get('epss_scores')}")
        for c in checks:
            print(f"  {'ok  ' if c.ok else 'FAIL'} {c.name:15} {c.summary}")
            for d in c.details[: (20 if not c.ok else 0)]:
                print(f"       {d}")
            if not c.ok and len(c.details) > 20:
                print(f"       … and {len(c.details) - 20} more")
    print(f"\n{len(images) - failed}/{len(images)} images agree")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
