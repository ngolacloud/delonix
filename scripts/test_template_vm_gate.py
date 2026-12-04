#!/usr/bin/env python3
"""Tests for `template_vm_gate.py`.

Each check is proved twice: on a template that is right, and on the DEFECT the
check exists for — the real one, copied from what the eight templates shipped
before #1042 was fixed. A gate that has never failed has not been tested.

No network, no `cargo`, and nothing read from the repository's own templates:
every case is a directory built here, so these tests say what the gate does
rather than what the templates currently happen to be.
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import template_vm_gate as g  # noqa: E402


def write(d: Path, rel: str, text: str) -> None:
    p = d / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


class Case(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.d = Path(self.tmp.name) / "app"
        self.d.mkdir()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def fails(self) -> list[str]:
        out: list[str] = []
        g.check_sources(self.d, out)
        g.check_network(self.d, out)
        g.check_release(self.d, out)
        g.check_execstart(self.d, out)
        return out


class Sources(Case):
    def test_a_shipped_path_passes(self) -> None:
        write(self.d, "cloud-init/user-data", "#cloud-config\n")
        write(self.d, "VMfile", "FROM ubuntu:24.04\nCOPY ./cloud-init/user-data /etc/cloud/cloud.cfg.d/99-a.cfg\n")
        self.assertEqual(self.fails(), [])

    def test_the_defect_that_shipped(self) -> None:
        """`COPY ./dist/__NAME__` with nothing that writes a `dist` to copy."""
        write(self.d, "package.json", '{"scripts": {"build": "tsc"}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nCOPY ./dist/__NAME__ /usr/local/bin/__NAME__\n")
        f = self.fails()
        self.assertTrue(any("dist/__NAME__" in x for x in f), f)

    def test_a_rule_named_after_the_path_passes_when_the_recipe_says_so(self) -> None:
        write(self.d, "package.json", '{"scripts": {"vmdist": "..."}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\n# run `pnpm vmdist` first\nCOPY ./vmdist /srv/a\n")
        self.assertEqual(self.fails(), [])

    def test_a_rule_the_recipe_never_mentions_fails(self) -> None:
        """Producible is not enough: the two-step build has to be written down."""
        write(self.d, "package.json", '{"scripts": {"vmdist": "..."}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nCOPY ./vmdist /srv/a\n")
        f = self.fails()
        self.assertTrue(any("no way to know about the step" in x for x in f), f)

    def test_copy_from_a_stage_is_not_a_host_path(self) -> None:
        write(self.d, "VMfile", "FROM ubuntu:24.04 AS b\nFROM ubuntu:24.04\nCOPY --from=b /src/app /usr/local/bin/app\n")
        self.assertEqual([x for x in self.fails() if "copies" in x], [])


class Network(Case):
    def test_installing_without_mentioning_network_fails(self) -> None:
        """What `go` and `rust` shipped: apt-get install, documented offline."""
        write(self.d, "VMfile", "FROM ubuntu:24.04\n# delonix vm image build -t a .\nRUN apt-get update && apt-get install -y curl\n")
        f = self.fails()
        self.assertTrue(any("--network" in x for x in f), f)

    def test_a_continuation_line_is_still_the_same_step(self) -> None:
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get update \\\n  && apt-get install -y curl\n")
        f = self.fails()
        self.assertTrue(any("--network" in x for x in f), f)

    def test_mentioning_network_passes(self) -> None:
        write(self.d, "VMfile", "FROM ubuntu:24.04\n# delonix vm image build --network -t a .\nRUN apt-get install -y curl\n")
        self.assertEqual(self.fails(), [])

    def test_a_spec_that_installs_with_network_unset_fails(self) -> None:
        write(self.d, "vm.yaml", 'version: 1\nimages:\n  a:\n    distro: ubuntu\n    release: "24.04"\n    packages:\n      install: [curl]\n')
        f = self.fails()
        self.assertTrue(any("network" in x for x in f), f)


class Release(Case):
    def test_the_two_recipes_must_agree(self) -> None:
        """What `node` shipped: 24.04 in one file, 26.04 in the other."""
        write(self.d, "VMfile", "FROM ubuntu:24.04\n")
        write(self.d, "vm.yaml", 'version: 1\nimages:\n  a:\n    distro: ubuntu\n    release: "26.04"\n')
        f = self.fails()
        self.assertTrue(any("two different images" in x for x in f), f)

    def test_agreement_passes(self) -> None:
        write(self.d, "VMfile", "FROM ubuntu:24.04\n")
        write(self.d, "vm.yaml", 'version: 1\nimages:\n  a:\n    distro: ubuntu\n    release: "24.04"\n')
        self.assertEqual(self.fails(), [])


class ExecStart(Case):
    def test_a_unit_pointing_at_nothing_fails(self) -> None:
        """The outward face of the defect: ExecStart=/usr/local/bin/__NAME__."""
        write(self.d, "cloud-init/user-data", "#cloud-config\nwrite_files:\n  - content: |\n      ExecStart=/usr/local/bin/__NAME__\n")
        write(self.d, "VMfile", "FROM ubuntu:24.04\nCOPY ./cloud-init/user-data /etc/cloud/cloud.cfg.d/99-a.cfg\n")
        f = self.fails()
        self.assertTrue(any("ExecStart=/usr/local/bin/__NAME__" in x for x in f), f)

    def test_a_path_under_a_copy_destination_passes(self) -> None:
        write(self.d, "vmdist/.keep", "")
        write(self.d, "package.json", '{"scripts": {"vmdist": "..."}}')
        write(self.d, "cloud-init/user-data", "#cloud-config\nwrite_files:\n  - content: |\n      ExecStart=/srv/a/.venv/bin/python -m a\n")
        write(self.d, "VMfile", "FROM ubuntu:24.04\n# pnpm vmdist\nCOPY ./vmdist /srv/a\nCOPY ./cloud-init/user-data /etc/cloud/cloud.cfg.d/99-a.cfg\n")
        self.assertEqual(self.fails(), [])

    def test_a_packaged_interpreter_passes(self) -> None:
        write(self.d, "cloud-init/user-data", "#cloud-config\nwrite_files:\n  - content: |\n      ExecStart=/usr/bin/node server.js\n")
        write(self.d, "VMfile", "FROM ubuntu:24.04\nCOPY ./cloud-init/user-data /etc/cloud/cloud.cfg.d/99-a.cfg\n")
        self.assertEqual(self.fails(), [])


class Discovery(unittest.TestCase):
    def test_every_template_with_a_recipe_is_checked(self) -> None:
        """The denominator comes off the disk: a ninth template is checked the
        moment it lands, with no list in the gate to update."""
        found = {d.name for d in g.templates()}
        self.assertTrue(found, "no template ships a VM recipe")
        for d in g.templates():
            self.assertTrue(
                (d / "VMfile").is_file() or (d / "vm.yaml").is_file(), d
            )
        # Every directory that HAS a recipe is in the list, and nothing else is.
        on_disk = {
            d.name
            for d in g.TEMPLATES.iterdir()
            if d.is_dir() and ((d / "VMfile").is_file() or (d / "vm.yaml").is_file())
        }
        self.assertEqual(found, on_disk)


class MiniYaml(unittest.TestCase):
    """The reader used when PyYAML is absent reads the same answers."""

    SPEC = (
        'version: 1\n'
        'images:\n'
        '  a:\n'
        '    distro: ubuntu\n'
        '    release: "24.04"\n'
        '    network: true\n'
        '    packages:\n'
        '      install: [curl, nodejs]\n'
        '    files:\n'
        '      - src: vmdist\n'
        '        dst: /srv/a\n'
        '        mode: "0755"\n'
        '    cloud_init: cloud-init/user-data\n'
    )

    def test_it_reads_what_the_gate_asks_for(self) -> None:
        img = g.mini_yaml(self.SPEC)
        self.assertEqual(img["release"], "24.04")
        self.assertTrue(img["network"])
        self.assertEqual(img["packages"]["install"], ["curl", "nodejs"])
        self.assertEqual(img["files"], [{"src": "vmdist", "dst": "/srv/a"}])
        self.assertEqual(img["cloud_init"], "cloud-init/user-data")

    def test_it_agrees_with_pyyaml_where_pyyaml_is_installed(self) -> None:
        try:
            import yaml
        except ImportError:
            self.skipTest("PyYAML not installed")
        full = yaml.safe_load(self.SPEC)["images"]["a"]
        mini = g.mini_yaml(self.SPEC)
        self.assertEqual(mini["release"], str(full["release"]))
        self.assertEqual(mini["network"], full["network"])
        self.assertEqual(mini["packages"]["install"], full["packages"]["install"])
        self.assertEqual(
            [f["src"] for f in mini["files"]], [f["src"] for f in full["files"]]
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
