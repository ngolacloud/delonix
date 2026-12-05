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
        g.check_runtime_floor(self.d, out)
        g.check_pnpm_settings(self.d, out)
        g.check_unit_delivery(self.d, out)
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


class UnitDelivery(Case):
    """A unit has to be installed by the recipe, never by cloud-init."""

    def fails(self) -> list[str]:
        out: list[str] = []
        g.check_unit_delivery(self.d, out)
        return out

    def test_the_defect_that_shipped_in_all_eight(self) -> None:
        """The unit in `write_files:` and the `systemctl enable` in `runcmd:`.

        Measured 2026-12-05: the image built, the guest booted,
        `/etc/systemd/system/app.service` was absent and nothing served,
        because `vm create`'s per-VM seed replaces both lists.
        """
        write(self.d, "cloud-init/user-data",
              "#cloud-config\nruncmd:\n  - systemctl enable app.service\n"
              "write_files:\n  - path: /etc/systemd/system/app.service\n"
              "    content: |\n      [Service]\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("write_files" in x for x in f), f)
        self.assertTrue(any("runcmd" in x for x in f), f)

    def test_the_flow_list_form_is_caught_too(self) -> None:
        """`- [systemctl, enable, x]`, which django used.

        A pattern wanting a space after `systemctl` let this through, and
        django was the one template that wrote it this way.
        """
        write(self.d, "cloud-init/user-data",
              "#cloud-config\nruncmd:\n  - [systemctl, enable, --now, app.service]\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("runcmd" in x for x in f), f)

    def test_a_unit_copied_and_enabled_by_the_recipe_passes(self) -> None:
        write(self.d, "deploy/vm/app.service", "[Service]\nExecStart=/usr/local/bin/app\n")
        write(self.d, "VMfile",
              "FROM ubuntu:26.04\nCOPY ./deploy/vm/app.service /etc/systemd/system/app.service\n"
              "RUN systemctl enable app.service\n")
        self.assertEqual(self.fails(), [])

    def test_a_unit_nobody_copies_fails(self) -> None:
        write(self.d, "deploy/vm/app.service", "[Service]\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\nRUN systemctl enable app.service\n")
        f = self.fails()
        self.assertTrue(any("nothing installs" in x for x in f), f)

    def test_copied_but_never_enabled_fails(self) -> None:
        """systemd starts what is ENABLED, so a copy alone boots it stopped."""
        write(self.d, "deploy/vm/app.service", "[Service]\n")
        write(self.d, "VMfile",
              "FROM ubuntu:26.04\nCOPY ./deploy/vm/app.service /etc/systemd/system/app.service\n")
        f = self.fails()
        self.assertTrue(any("never `systemctl enable`s it" in x for x in f), f)

    def test_the_vm_yaml_must_enable_it_as_well_as_the_VMfile(self) -> None:
        """Two recipes, one project: a unit enabled in only one of them means
        the two produce different images, which `check_release` forbids for the
        base and this forbids for the units."""
        write(self.d, "deploy/vm/app.service", "[Service]\n")
        write(self.d, "VMfile",
              "FROM ubuntu:26.04\nCOPY ./deploy/vm/app.service /etc/systemd/system/app.service\n"
              "RUN systemctl enable app.service\n")
        write(self.d, "vm.yaml",
              'images:\n  a:\n    distro: ubuntu\n    release: "26.04"\n    tag: a:latest\n'
              "    files:\n      - src: deploy/vm/app.service\n"
              "        dst: /etc/systemd/system/app.service\n")
        f = self.fails()
        self.assertTrue(any("vm.yaml" in x for x in f), f)


class ExecStartFollowsTheUnit(Case):
    """`check_execstart` must read the unit wherever the unit lives."""

    def fails(self) -> list[str]:
        out: list[str] = []
        g.check_execstart(self.d, out)
        return out

    def test_a_unit_under_deploy_vm_is_read(self) -> None:
        """Before this, the check read only `cloud-init/user-data`, so moving
        the unit out made it pass by ABSENCE — the worst kind of green."""
        write(self.d, "deploy/vm/app.service", "[Service]\nExecStart=/usr/local/bin/app\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("ExecStart=/usr/local/bin/app" in x for x in f), f)

    def test_and_passes_when_the_recipe_puts_it_there(self) -> None:
        write(self.d, "dist/app", "x")
        write(self.d, "deploy/vm/app.service", "[Service]\nExecStart=/usr/local/bin/app\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\nCOPY ./dist/app /usr/local/bin/app\n")
        self.assertEqual(self.fails(), [])


class RuntimeFloor(Case):
    """A release that ships less than the template's own manifest demands."""

    def fails(self) -> list[str]:
        """Only this check. The minimal fixtures below are not whole recipes,
        so the other checks would fire on what they leave out."""
        out: list[str] = []
        g.check_runtime_floor(self.d, out)
        return out

    def test_the_laravel_defect_that_shipped(self) -> None:
        """`config.platform.php = 8.4.1` on a release that ships PHP 8.3."""
        write(self.d, "composer.json", '{"require": {"php": "^8.3"}, '
                                       '"config": {"platform": {"php": "8.4.1"}}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get install -y php-cli php-fpm\n")
        f = self.fails()
        self.assertTrue(any("ships php 8.3" in x for x in f), f)

    def test_the_same_manifest_on_a_release_that_ships_enough(self) -> None:
        write(self.d, "composer.json", '{"require": {"php": "^8.3"}, '
                                       '"config": {"platform": {"php": "8.4.1"}}}')
        write(self.d, "VMfile", "FROM ubuntu:26.04\nRUN apt-get install -y php-cli php-fpm\n")
        self.assertEqual(self.fails(), [])

    def test_require_php_alone_is_read_when_there_is_no_platform(self) -> None:
        """`require.php` is the softer floor, and 24.04 meets `^8.3`.

        Pinned because reading ONLY this line is what put laravel on 24.04:
        the gate must still read it, and must still prefer `config.platform`.
        """
        write(self.d, "composer.json", '{"require": {"php": "^8.3"}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get install -y php-cli\n")
        self.assertEqual(self.fails(), [])
        self.assertEqual(
            g.declared_floor(self.d), ("php", "8.3", "composer.json: require.php")
        )

    def test_a_template_that_installs_no_runtime_has_no_floor(self) -> None:
        """`go` and `rust` copy a binary built on the host.

        Their `go.mod`/`Cargo.toml` floor is about the HOST's toolchain, and
        inventing a guest floor from it would fail a recipe that is correct.
        """
        write(self.d, "package.json", '{"engines": {"node": ">=22"}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get install -y ca-certificates\n")
        self.assertEqual(self.fails(), [])

    def test_node_22_does_not_fit_on_18(self) -> None:
        write(self.d, "package.json", '{"engines": {"node": ">=22"}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get install -y nodejs\n")
        f = self.fails()
        self.assertTrue(any("node 18.19.1" in x for x in f), f)

    def test_an_unmeasured_release_is_not_waved_through(self) -> None:
        """Silence about a base is not a pass.

        Measured versions are the gate's whole basis, so a release with none
        must stop the build rather than be assumed adequate.
        """
        write(self.d, "package.json", '{"engines": {"node": ">=22"}}')
        write(self.d, "VMfile", "FROM ubuntu:30.04\nRUN apt-get install -y nodejs\n")
        f = self.fails()
        self.assertTrue(any("no MEASURED" in x for x in f), f)

    def test_the_package_name_must_be_a_whole_word(self) -> None:
        """`php-fpm` must not make `php` look installed by `libphp-x`."""
        write(self.d, "composer.json", '{"config": {"platform": {"php": "8.4.1"}}}')
        write(self.d, "VMfile", "FROM ubuntu:24.04\nRUN apt-get install -y libphp-embed\n")
        self.assertEqual(self.fails(), [])

    def test_vm_yaml_decides_when_both_are_present(self) -> None:
        """The release the gate judges is the one `vm.yaml` declares.

        `check_release` already forbids the two disagreeing; this pins WHICH
        one the floor is measured against, so a laravel-shaped fix that
        touches only the VMfile cannot read as green.
        """
        write(self.d, "composer.json", '{"config": {"platform": {"php": "8.4.1"}}}')
        write(self.d, "VMfile", "FROM ubuntu:26.04\nRUN apt-get install -y php-cli\n")
        write(self.d, "vm.yaml", 'images:\n  a:\n    distro: ubuntu\n    release: "24.04"\n    tag: a:latest\n')
        f = self.fails()
        self.assertTrue(any("ships php 8.3" in x for x in f), f)


class PnpmSettings(Case):
    """`vmdist` has to carry the file pnpm reads `overrides` from."""

    def fails(self) -> list[str]:
        """Only this check. The minimal fixtures below are not whole recipes,
        so the other checks would fire on what they leave out."""
        out: list[str] = []
        g.check_pnpm_settings(self.d, out)
        return out

    def test_the_nestjs_defect_that_shipped(self) -> None:
        write(self.d, "pnpm-workspace.yaml", 'overrides:\n  "js-yaml@<5.4.1": "^5.4.1"\n')
        write(self.d, "package.json",
              '{"scripts": {"vmdist": "pnpm build && cp -R dist package.json pnpm-lock.yaml vmdist/"}}')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("ERR_PNPM_LOCKFILE_CONFIG_MISMATCH" in x for x in f), f)

    def test_carrying_it_passes(self) -> None:
        write(self.d, "pnpm-workspace.yaml", 'overrides:\n  "js-yaml@<5.4.1": "^5.4.1"\n')
        write(self.d, "package.json",
              '{"scripts": {"vmdist": "cp -R dist package.json pnpm-workspace.yaml vmdist/"}}')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_a_template_without_the_file_is_not_asked_for_it(self) -> None:
        write(self.d, "package.json", '{"scripts": {"vmdist": "cp -R dist vmdist/"}}')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_the_body_is_read_not_the_invoking_command(self) -> None:
        """`rules()` answers `pnpm vmdist`, which never mentions the file.

        Reading that instead of the script body made the check pass on the
        broken template AND fail on the fixed one — the bug this pins.
        """
        write(self.d, "package.json",
              '{"scripts": {"vmdist": "cp pnpm-workspace.yaml vmdist/"}}')
        self.assertIn("pnpm-workspace.yaml", g.producer_body(self.d, "vmdist"))
        self.assertEqual(g.rules(self.d).get("vmdist"), "pnpm vmdist")

    def test_a_makefile_rule_body_is_read_too(self) -> None:
        write(self.d, "Makefile", "vmdist:\n\tcp pnpm-workspace.yaml vmdist/\n\nrun:\n\techo no\n")
        body = g.producer_body(self.d, "vmdist")
        self.assertIn("pnpm-workspace.yaml", body)
        self.assertNotIn("echo no", body)


class UnitSpecifiers(Case):
    """`%` in an `Exec*=` line belongs to systemd, not to the shell."""

    def fails(self) -> list[str]:
        out: list[str] = []
        g.check_unit_specifiers(self.d, out)
        return out

    def test_the_laravel_defect_that_shipped(self) -> None:
        """`printf "APP_KEY=base64:%s\\n"` in a unit file.

        Measured 2026-12-05 in the guest: systemd expanded `%s` to the
        account's shell, `.env` got `APP_KEY=base64:/bin/sh`, the unit's own
        `grep -q "^APP_KEY="` was then satisfied for ever, and
        `app:check-config` refused with `APP_KEY: must be "base64:" followed
        by 32 random bytes`.
        """
        write(self.d, "deploy/vm/app.service",
              '[Service]\nExecStartPre=/bin/sh -c \'printf "K=base64:%s\\n" "$(x)"\'\n')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("%s" in x for x in f), f)

    def test_the_escaped_form_passes(self) -> None:
        write(self.d, "deploy/vm/app.service",
              '[Service]\nExecStartPre=/bin/sh -c \'printf "K=base64:%%s\\n" "$(x)"\'\n')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_a_deliberate_specifier_outside_exec_is_left_alone(self) -> None:
        """`%i` in a `Description=` is text, and `%h` in `WorkingDirectory=`
        is a specifier systemd is MEANT to expand. The check reads `Exec*`
        only, which is where a shell is on the other side of the expansion."""
        write(self.d, "deploy/vm/app.service",
              "[Unit]\nDescription=app %i\n[Service]\nWorkingDirectory=%h/app\n"
              "ExecStart=/usr/bin/app\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_a_unit_inside_cloud_init_is_not_this_checks_business(self) -> None:
        """`check_unit_delivery` already refuses it; reading it here would
        report the same defect twice and parse YAML as a unit file."""
        write(self.d, "cloud-init/user-data",
              "#cloud-config\nwrite_files:\n  - path: /etc/systemd/system/app.service\n"
              "    content: |\n      ExecStart=/bin/sh -c 'printf \"%s\" x'\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_runs_of_percent_are_read_pairwise(self) -> None:
        self.assertIsNone(g.live_specifier('ExecStart=printf "%%s"'))
        self.assertEqual(g.live_specifier('ExecStart=printf "%%%s"'), "%s")
        self.assertIsNone(g.live_specifier("ExecStart=/bin/true"))
        self.assertIsNone(g.live_specifier("ExecStart=/bin/echo %"))


class FpmPoolValues(Case):
    """php-fpm reads a bare `false` as empty and refuses the pool."""

    def fails(self) -> list[str]:
        out: list[str] = []
        g.check_fpm_pool_values(self.d, out)
        return out

    def test_the_laravel_defect_that_shipped(self) -> None:
        """Measured 2026-12-05: `ERROR: [...pool.d/plv.conf:29] empty value`,
        `FPM initialization failed`, five restarts, nothing listening."""
        write(self.d, "deploy/vm/php-fpm-pool.conf",
              "[app]\nuser = app\nenv[APP_DEBUG] = false\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        f = self.fails()
        self.assertTrue(any("APP_DEBUG" in x and "empty" in x.lower() for x in f), f)

    def test_quoting_it_passes(self) -> None:
        write(self.d, "deploy/vm/php-fpm-pool.conf",
              '[app]\nuser = app\nenv[APP_DEBUG] = "false"\n')
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_a_boolean_directive_may_be_false(self) -> None:
        """php-fpm demands a non-empty string for `env[...]` only; the same
        file's `decorate_workers_output = no` is correct, and a check that
        flagged it would be asking for a change that breaks the log format."""
        write(self.d, "deploy/vm/php-fpm-pool.conf",
              "[app]\nenv[A] = 1\ndecorate_workers_output = no\npm.max_children = 10\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
        self.assertEqual(self.fails(), [])

    def test_a_conf_that_is_not_a_pool_is_not_read(self) -> None:
        write(self.d, "deploy/vm/nginx-site.conf",
              "server {\n  listen 8000;\n  gzip off;\n}\n")
        write(self.d, "VMfile", "FROM ubuntu:26.04\n")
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
