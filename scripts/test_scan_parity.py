#!/usr/bin/env python3
"""Tests for `scripts/scan_parity.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

The parity script is a gate on a SCANNER, and a gate that is green on its first
run proves nothing: each check below is shown failing on the one difference it
exists for, and passing when that difference is declared `known`. The case that
was a real defect: folding a CVE found in two packages kept only one of them, so
a KEV or an EPSS carried by the other passed unseen (measured 2026-12-10 with a
mutation on CVE-2023-50387, in libsystemd0 and libudev1).
"""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("scan_parity", HERE / "scan_parity.py")
sp = importlib.util.module_from_spec(spec)
sys.modules["scan_parity"] = sp  # the dataclasses look their module up here
spec.loader.exec_module(sp)


def dx_doc(*vulns, uncovered=None):
    return {"release": "Debian:12", "uncovered": uncovered, "vulnerabilities": list(vulns)}


def dxv(cve, pkg, fixed="2", sev="high", kev=False, epss=None):
    return {
        "id": cve,
        "package": pkg,
        "fixed": fixed,
        "severity": sev,
        "kev": {"date_added": "2023-11-21", "ransomware": False} if kev else None,
        "epss": {"probability": epss, "percentile": 0.5} if epss is not None else None,
    }


def trivy_doc(*vulns, cls="os-pkgs"):
    return {"Results": [{"Class": cls, "Vulnerabilities": list(vulns)}]}


def tv(cve, pkg, fixed="2", sev="HIGH"):
    return {"VulnerabilityID": cve, "PkgName": pkg, "FixedVersion": fixed, "Severity": sev}


def grype_doc(*matches):
    return {"matches": list(matches)}


def gm(cve, pkg, fixed=True, sev="High", kev=False, epss=None, vid=None, typ="deb"):
    v = {
        "id": vid or cve,
        "severity": sev,
        "fix": {"state": "fixed" if fixed else "not-fixed"},
        "knownExploited": [{"cve": cve}] if kev else [],
        "epss": [{"cve": cve, "epss": epss}] if epss is not None else [],
    }
    related = [{"id": cve}] if vid else []
    return {"vulnerability": v, "relatedVulnerabilities": related, "artifact": {"name": pkg, "type": typ}}


def run(dx, tvd, grd, known=()):
    findings, meta = sp.read_delonix(dx)
    checks = sp.judge(findings, meta, sp.read_trivy(tvd), sp.read_grype(grd), list(known))
    return {c.name: c for c in checks}


AGREE = (
    dx_doc(dxv("CVE-1", "libc6", epss=0.6, kev=True), dxv("CVE-2", "zlib1g", sev="low")),
    trivy_doc(tv("CVE-1", "libc6"), tv("CVE-2", "zlib1g", sev="LOW")),
    grype_doc(gm("CVE-1", "libc6", kev=True, epss=0.61), gm("CVE-2", "zlib1g", sev="Negligible")),
)


class ScanParity(unittest.TestCase):
    def test_three_scanners_that_agree_pass_every_check(self):
        checks = run(*AGREE)
        self.assertTrue(all(c.ok for c in checks.values()), {n: c.summary for n, c in checks.items()})

    def test_uncovered_fails_even_with_no_findings(self):
        checks = run(dx_doc(uncovered="the feed for Debian:12 is frozen"), trivy_doc(), grype_doc())
        self.assertFalse(checks["coverage"].ok)

    def test_a_fix_both_others_report_and_delonix_misses_fails(self):
        dx = dx_doc(dxv("CVE-1", "libc6", epss=0.6, kev=True))
        checks = run(dx, AGREE[1], AGREE[2])
        self.assertFalse(checks["missed"].ok)
        self.assertEqual(checks["missed"].details, ["CVE-2 zlib1g"])
        # Declared and explained, it passes — and only that pair is excused.
        known = [{"check": "missed", "id": "CVE-2", "package": "zlib1g", "why": "test"}]
        self.assertTrue(run(dx, AGREE[1], AGREE[2], known)["missed"].ok)

    def test_a_fix_only_one_other_tool_reports_is_not_a_miss(self):
        dx = dx_doc(dxv("CVE-1", "libc6", epss=0.6, kev=True))
        grd = grype_doc(gm("CVE-1", "libc6", kev=True, epss=0.61))
        self.assertTrue(run(dx, AGREE[1], grd)["missed"].ok)

    def test_a_fix_nobody_else_reports_fails(self):
        dx = dx_doc(*AGREE[0]["vulnerabilities"], dxv("CVE-9", "bash"))
        checks = run(dx, AGREE[1], AGREE[2])
        self.assertFalse(checks["extra"].ok)
        self.assertEqual(checks["extra"].details, ["CVE-9 bash"])

    def test_severity_below_the_agreement_floor_fails(self):
        dx = dx_doc(dxv("CVE-1", "libc6", sev="critical", epss=0.6, kev=True), dxv("CVE-2", "zlib1g", sev="low"))
        checks = run(dx, AGREE[1], AGREE[2])
        self.assertFalse(checks["severity"].ok)
        self.assertIn("CVE-1 delonix critical, grype high", checks["severity"].details)
        # trivy's disagreement is reported, never judged.
        self.assertTrue(checks["severity-trivy"].ok)

    def test_negligible_is_low_and_a_dsa_is_its_cve(self):
        grd = grype_doc(
            gm("CVE-1", "libc6", kev=True, epss=0.61, vid="DSA-5514-1"),
            gm("CVE-2", "zlib1g", sev="Negligible"),
        )
        checks = run(AGREE[0], AGREE[1], grd)
        self.assertTrue(checks["severity"].ok, checks["severity"].details)
        self.assertTrue(checks["missed"].ok, checks["missed"].details)

    def test_kev_and_epss_are_folded_over_every_package_of_a_cve(self):
        # The defect: CVE-1 in two packages, the KEV and a far EPSS only on the
        # FIRST one. Keeping the last package hid both.
        dx = dx_doc(
            dxv("CVE-1", "libsystemd0", kev=True, epss=0.95),
            dxv("CVE-1", "libudev1", epss=0.2),
            dxv("CVE-2", "zlib1g", sev="low"),
        )
        tvd = trivy_doc(tv("CVE-1", "libsystemd0"), tv("CVE-1", "libudev1"), tv("CVE-2", "zlib1g", sev="LOW"))
        grd = grype_doc(
            gm("CVE-1", "libsystemd0", epss=0.2),
            gm("CVE-1", "libudev1", epss=0.2),
            gm("CVE-2", "zlib1g", sev="Negligible"),
        )
        checks = run(dx, tvd, grd)
        self.assertFalse(checks["kev"].ok)
        self.assertFalse(checks["epss"].ok)

    def test_language_packages_are_left_out(self):
        tvd = {"Results": AGREE[1]["Results"] + [{"Class": "lang-pkgs", "Vulnerabilities": [tv("CVE-7", "pip")]}]}
        grd = grype_doc(*AGREE[2]["matches"], gm("CVE-7", "pip", typ="python"))
        self.assertTrue(run(AGREE[0], tvd, grd)["missed"].ok)

    def test_unfixed_differences_are_reported_not_judged(self):
        grd = grype_doc(*AGREE[2]["matches"], gm("CVE-5", "perl-base", fixed=False))
        checks = run(*AGREE[:2], grd)
        self.assertTrue(checks["unfixed"].ok)
        self.assertIn("grype 1", checks["unfixed"].summary)


if __name__ == "__main__":
    unittest.main(verbosity=0)
