#!/usr/bin/env python3
"""Unit tests for `scripts/vm_image_defaults_gate.py` — stdlib `unittest`, no
network (the registry is a fake `http` callable).

Each disagreement the gate exists to catch is reproduced by editing the REAL
source text and checking the gate names it — a test over a hand-written excerpt
would prove the regex, not that it still reads the file the engine compiles.

Run: python3 scripts/test_vm_image_defaults_gate.py
"""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import vm_image_defaults_gate as g  # noqa: E402

RS = g.VMIMAGE_RS.read_text()
IMG = g.VM_IMAGE_YML.read_text()
APP = g.VM_APPLIANCES_YML.read_text()


def findings(rs=RS, img=IMG, app=APP):
    return g.consistency(g.parse_vmimage(rs), g.parse_workflows(img, app))


class TheRealTree(unittest.TestCase):
    def test_reads_the_three_official_repositories(self):
        d = g.parse_vmimage(RS)
        self.assertEqual(set(d.repos), {"k8s", "base", "appliances"})
        self.assertEqual(d.repos["k8s"].default_tag, d.k8s_version)
        self.assertIsNone(d.repos["appliances"].default_tag)

    def test_the_tree_is_consistent(self):
        self.assertEqual(findings(), [])

    def test_the_distro_base_source_is_the_pull_source_not_the_local_name(self):
        # `official_distro_base` builds `delonix-vm-base:{tag}` (local) BEFORE
        # the pull source; reading the first one was this gate's own first bug.
        d = g.parse_vmimage(RS)
        self.assertIn("/", d.distro_base_repo)

    def test_the_appliances_have_no_default_so_are_not_asked(self):
        refs = g.default_refs(g.parse_vmimage(RS))
        self.assertEqual(len(refs), 2)
        self.assertFalse(any("appliances" in r for r in refs))


class Disagreements(unittest.TestCase):
    def test_the_workflow_publishing_a_different_default_version(self):
        # The 2026-12-02 case: code 1.37, workflow 1.36.
        bad = IMG.replace('default: "1.37"', 'default: "1.36"', 1)
        self.assertNotEqual(bad, IMG)
        self.assertTrue(any("k8s_version" in f for f in findings(img=bad)))

    def test_the_official_image_on_another_version(self):
        v = g.parse_vmimage(RS).k8s_version
        bad = RS.replace(f'delonix-vm-k8s:{v}";', 'delonix-vm-k8s:0.0";', 1)
        self.assertNotEqual(bad, RS)
        self.assertTrue(any("OFFICIAL_VM_IMAGE" in f for f in findings(rs=bad)))

    def test_a_repository_moved_in_the_table_only(self):
        bad = RS.replace('repo: "ghcr.io/ngolacloud/delonix-vm-base"',
                         'repo: "ghcr.io/elsewhere/delonix-vm-base"', 1)
        self.assertNotEqual(bad, RS)
        got = findings(rs=bad)
        for what in ("OFFICIAL_VM_BASE_IMAGE", "official_distro_base", "publishes the base"):
            self.assertTrue(any(what in f for f in got), (what, got))

    def test_the_appliances_workflow_publishing_elsewhere(self):
        bad = APP.replace('default: "ghcr.io/ngolacloud/delonix-vm-appliances"',
                          'default: "ghcr.io/elsewhere/delonix-vm-appliances"', 1)
        self.assertNotEqual(bad, APP)
        self.assertTrue(any("vm-appliances.yml" in f for f in findings(app=bad)))

    def test_a_reshaped_source_fails_instead_of_passing(self):
        with self.assertRaises(g.ParseError):
            g.parse_vmimage(RS.replace("OFFICIAL_REPOS", "OFFICIAL_REPOSITORIES"))


def fake_registry(published, token_status=200, manifest_status_for_private=401):
    """A ghcr-shaped registry: anonymous HEAD gets a 401 bearer challenge, the
    token endpoint hands an anonymous token, and the manifest answers 200 for a
    published ref."""
    def http(method, url, headers):
        if "/token" in url:
            body = json.dumps({"token": "anon"}).encode() if token_status == 200 else b""
            return token_status, {}, body
        ref = url.replace("https://", "").replace("/v2/", "/").replace("/manifests/", ":")
        if "authorization" not in {k.lower() for k in headers}:
            return 401, {"www-authenticate":
                         'Bearer realm="https://ghcr.io/token",service="ghcr.io"'}, b""
        return (200 if ref in published else manifest_status_for_private), {}, b""
    return http


class Presence(unittest.TestCase):
    REF = "ghcr.io/ngolacloud/delonix-vm-k8s:1.37"

    def test_a_published_ref_resolves(self):
        self.assertTrue(g.resolves(self.REF, fake_registry({self.REF})))

    def test_an_absent_ref_does_not(self):
        self.assertFalse(g.resolves(self.REF, fake_registry(set(), manifest_status_for_private=404)))

    def test_a_private_ref_is_as_missing_as_an_absent_one(self):
        # ghcr refuses the anonymous token for a private package.
        self.assertFalse(g.resolves(self.REF, fake_registry({self.REF}, token_status=403)))

    def test_an_unexpected_answer_is_cannot_ask_not_missing(self):
        missing, unknown = g.presence([self.REF], fake_registry(set(), manifest_status_for_private=503))
        self.assertEqual(missing, [])
        self.assertEqual(len(unknown), 1)

    def test_an_unreachable_registry_refuses_to_judge(self):
        def down(*_):
            raise OSError("network is unreachable")
        missing, unknown = g.presence([self.REF], down)
        self.assertEqual((missing, len(unknown)), ([], 1))


class Main(unittest.TestCase):
    def test_exit_codes(self):
        refs = g.default_refs(g.parse_vmimage(RS))
        self.assertEqual(g.main([], http=None), g.RC_OK)
        self.assertEqual(g.main(["--remote"], http=fake_registry(set(refs))), g.RC_OK)
        self.assertEqual(g.main(["--remote"], http=fake_registry(set(refs[:1]), manifest_status_for_private=404)),
                         g.RC_FINDING)

        def down(*_):
            raise OSError("down")
        self.assertEqual(g.main(["--remote"], http=down), g.RC_CANNOT_MEASURE)


if __name__ == "__main__":
    unittest.main()
