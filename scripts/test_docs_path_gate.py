#!/usr/bin/env python3
"""Tests for `scripts/docs_path_gate.py`, run by the CI job `script-tests`.

The first two cases are the measured bugs the gate was written for; if either
of them ever passes again, the gate has stopped guarding anything.
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GATE = Path(__file__).resolve().parent / "docs_path_gate.py"

BLOB = "https://github.com/ngolacloud/delonix/blob/main"


def run(docs: dict[str, str], tree: tuple[str, ...] = (),
        allow: str | None = None,
        args: tuple[str, ...] = (),
        shallow: bool = False) -> subprocess.CompletedProcess:
    """Run the gate in a throwaway tree.

    `docs` are the files it scans, `tree` the source files that exist. The gate
    resolves its root from its own location, so copying it into the temp tree is
    all the redirection needed — and the temp tree is not a git repository, so
    the rename lookup degrades to "no hint" instead of reading this repo's
    history by accident.
    """
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "scripts").mkdir()
        gate = root / "scripts" / "docs_path_gate.py"
        gate.write_text(GATE.read_text(encoding="utf-8"), encoding="utf-8")
        for rel, body in docs.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(body, encoding="utf-8")
        for rel in tree:
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("// source\n", encoding="utf-8")
        if shallow:
            # `git init` plus the marker file git itself uses: that is exactly
            # what `--is-shallow-repository` reads, so this is the real
            # condition and not a stub of it.
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            (root / ".git" / "shallow").write_text("", encoding="utf-8")
        if allow is not None:
            (root / "scripts" / "docs_path_allow.tsv").write_text(
                allow, encoding="utf-8")
        return subprocess.run(
            [sys.executable, str(gate), *args],
            capture_output=True, text=True, cwd=root,
        )


class ASymbolAfterThePath(unittest.TestCase):
    """`<path>:<symbol>` — the path check alone cannot see a symbol that moved.

    Measured 2026-12-18 on `b0b179033`: of the 905 citations carrying a symbol,
    46 named something that is not in the file cited. Five of them were VM knobs
    that moved from `delonix-vm` to the two VMM providers while
    `delonix-vm/src/lib.rs` stayed behind, 3900 lines of it, so every stale row
    in `environment-variables.md` resolved and passed.
    """

    VM = "crates/adapters/delonix-vm/src/lib.rs"
    LIBVIRT = "crates/providers/delonix-provider-libvirt/src/lib.rs"

    def test_a_symbol_that_moved_to_another_crate_fails(self):
        r = run({
            "docs/dev/environment-variables.md":
                f"| `DELONIX_VM_CPU_QUOTA_CORES` | `{self.VM}:cpu_quota_micros` |\n",
            self.VM: "fn something_else() {}\n",
            self.LIBVIRT: "fn cpu_quota_micros(vcpus: u32) -> Option<u64> {}\n",
        })
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn(f"{self.VM}:cpu_quota_micros", r.stderr)
        self.assertIn("docs/dev/environment-variables.md:1", r.stderr)

    def test_it_says_which_crate_the_symbol_moved_to(self):
        """A citation to fix is worth nothing without the address to fix it to."""
        r = run({
            "docs/dev/environment-variables.md": f"`{self.VM}:cpu_quota_micros`\n",
            self.VM: "fn something_else() {}\n",
            self.LIBVIRT: "fn cpu_quota_micros() {}\n",
        })
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn(f"it is in {self.LIBVIRT}", r.stderr)

    def test_a_symbol_the_cited_file_holds_passes(self):
        """The fixture that distinguishes: same file, same shape, right symbol.

        Without this one, a check that failed every symbol citation would look
        exactly as green as a check that works.
        """
        r = run({
            "docs/dev/environment-variables.md":
                f"`{self.LIBVIRT}:cpu_quota_micros`\n",
            self.LIBVIRT: "fn cpu_quota_micros(vcpus: u32) -> Option<u64> {}\n",
        })
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("name a symbol name one the file holds", r.stdout)

    def test_a_symbol_nowhere_in_the_tree_says_so(self):
        """`NetworkProvider` and `ipv6_sdn_enabled` were both of these."""
        r = run({
            "docs/dev/crates.md": f"`{self.VM}:NetworkProvider`\n",
            self.VM: "fn something_else() {}\n",
        })
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("nowhere under crates/ or bins/", r.stderr)

    def test_a_common_word_does_not_pretend_to_be_located(self):
        """One of the 46 named `collect`, which is in 340 files.

        Naming the first of those as though it were the answer sends the reader
        somewhere arbitrary, which is worse than admitting the name is too
        common to locate.
        """
        holders = {f"crates/c{i}/src/lib.rs": "fn collect() {}\n" for i in range(7)}
        r = run({
            "docs/dev/crates.md":
                "`crates/interfaces/delonix-mgmt/src/dashstats.rs:collect`\n",
            "crates/interfaces/delonix-mgmt/src/dashstats.rs": "fn stats() {}\n",
            **holders,
        })
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("common word", r.stderr)

    def test_an_exception_silences_one_symbol_and_not_the_file(self):
        """The allow key carries the symbol, so the exception is that narrow."""
        docs = {
            "docs/dev/crates.md":
                f"`{self.VM}:gone_on_purpose` and `{self.VM}:also_gone`\n",
            self.VM: "fn something_else() {}\n",
        }
        allow = (f"docs/dev/crates.md\t{self.VM}:gone_on_purpose\t"
                 "named for a thing outside the tree\n")
        r = run(docs, allow=allow)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertNotIn("gone_on_purpose", r.stderr)
        self.assertIn("also_gone", r.stderr)

    def test_both_symbols_on_one_line_are_checked(self):
        """Why this does not ride on `citations()`.

        That generator de-duplicates by PATH per line — deliberately, so the
        count in the ok line stays honest — and the environment-variable tables
        really do cite one file twice on one line with two different symbols.
        """
        r = run({
            "docs/dev/environment-variables.md":
                f"`{self.VM}:first_one` then `{self.VM}:second_one`\n",
            self.VM: "fn first_one() {}\n",
        })
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertNotIn("first_one", r.stderr)
        self.assertIn("second_one", r.stderr)

    def test_suggest_emits_the_symbol_in_the_key(self):
        """`--suggest` has to paste into the allow file as-is, symbol included."""
        r = run(
            {"docs/dev/crates.md": f"`{self.VM}:gone_on_purpose`\n",
             self.VM: "fn something_else() {}\n"},
            args=("--suggest",),
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"docs/dev/crates.md\t{self.VM}:gone_on_purpose\t", r.stdout)


class TheBugsItWasWrittenFor(unittest.TestCase):
    def test_a_path_left_behind_by_a_git_mv_fails(self):
        """1325 citations survived the 2026-11-04 moves with every gate green."""
        r = run(
            {"docs/dev/architecture.md":
             "The record lives in `bins/delonix-runtime-bin/src/cmd/container.rs`.\n"},
            tree=("bins/delonix/src/cmd/container.rs",),
        )
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("bins/delonix-runtime-bin/src/cmd/container.rs", r.stderr)
        self.assertIn("docs/dev/architecture.md:1", r.stderr)

    def test_a_stale_blob_url_on_a_generated_page_fails(self):
        """The 69 command pages each served a 404 built from one constant."""
        r = run(
            {"docs/commands/run.html":
             f"<a href=\"{BLOB}/bins/delonix-runtime-bin/src/cmd/container.rs\">"
             "cmd/container.rs</a>\n"},
            tree=("bins/delonix/src/cmd/container.rs",),
        )
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("bins/delonix-runtime-bin/src/cmd/container.rs", r.stderr)

    def test_a_blob_url_that_resolves_passes(self):
        r = run(
            {"docs/commands/run.html":
             f"<a href=\"{BLOB}/bins/delonix/src/cmd/container.rs\">x</a>\n"},
            tree=("bins/delonix/src/cmd/container.rs",),
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("exist in the tree", r.stdout)


class DirectoryCitations(unittest.TestCase):
    """46 of 384 directory citations pointed at nothing once the files were fixed."""

    def test_a_moved_crate_directory_fails(self):
        r = run({"docs/dev/architecture.md": "the CLI lives in `bins/delonix-runtime-bin`\n"},
                tree=("bins/delonix/src/main.rs",))
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("bins/delonix-runtime-bin", r.stderr)

    def test_a_directory_that_exists_passes(self):
        r = run({"docs/dev/architecture.md": "the CLI lives in `bins/delonix`\n"},
                tree=("bins/delonix/src/main.rs",))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_bare_directory_outside_crates_and_bins_is_not_a_citation(self):
        """`docs/dev` and `scripts/` are said constantly and exist; no anchor there."""
        r = run({"docs/dev/architecture.md": "see `docs/nowhere` and `scripts/gone`\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_file_path_is_not_also_counted_as_its_directory(self):
        r = run({"docs/dev/crates.md": "`bins/delonix/src/main.rs`\n"},
                tree=("bins/delonix/src/main.rs",), args=("--list",))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(r.stdout.count("bins/delonix"), 1, r.stdout)


class WhenItCannotGiveTheHint(unittest.TestCase):
    """CI checks out with `fetch-depth: 1`, so the rename history is empty."""

    DOC = {"docs/dev/architecture.md": "`bins/delonix-runtime-bin/src/main.rs`\n"}

    def test_a_shallow_checkout_is_named_as_the_reason(self):
        r = run(self.DOC, shallow=True)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("shallow checkout", r.stderr)
        self.assertIn("fetch-depth: 1", r.stderr)

    def test_outside_a_repository_it_stays_quiet(self):
        """No git at all is not a shallow clone, and must not be reported as one."""
        r = run(self.DOC)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertNotIn("shallow checkout", r.stderr)


class WhatIsNotACitation(unittest.TestCase):
    def test_an_absolute_host_path_is_not_read_as_a_repo_path(self):
        """`userData: "@/etc/delonix/examples/user-data.yaml"` is on the HOST.

        The gate's first draft used `\\b` and reported this as a missing
        `examples/user-data.yaml` in three places.
        """
        r = run({"docs/kinds.html":
                 'userData: "@/etc/delonix/examples/user-data.yaml"\n'})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_crate_relative_tests_path_is_not_anchored(self):
        """18 of 19 `tests/…` citations were crate-relative — see the docstring."""
        r = run({"docs/dev/crates.md": "its `tests/live.rs` covers the driver\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_url_to_another_project_is_not_a_citation(self):
        r = run({"docs/dev/rust-primer.md":
                 "see https://github.com/tokio-rs/tokio/blob/master/src/lib.rs\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_dated_historical_record_is_not_scanned(self):
        """Rewriting it would erase the record — same rule as docs_cli_gate."""
        r = run({"docs/releases/v0.md":
                 "`bins/delonix-runtime-bin/src/main.rs` was the entry point.\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_the_generated_handbook_is_not_scanned_twice(self):
        r = run({"docs/handbook/en/architecture.html":
                 "<code>bins/delonix-runtime-bin/src/main.rs</code>\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


class RelativeLinks(unittest.TestCase):
    """A path goes stale when the FILE moves; a link when the DOCUMENT moves."""

    ADR = "docs/adr/0033-oci-runtime-hooks.md"

    def test_a_translation_that_kept_the_english_depth_fails(self):
        """The measured bug: 27 dead links in docs/dev/fr-FR, every gate green.

        `../adr/…` is right from `docs/dev/` and one level short from
        `docs/dev/fr-FR/`. pt-AO and zh-CN get it right in all 18 files, so only
        a check tells you which of the three translations is the odd one.
        """
        r = run(
            {"docs/dev/fr-FR/cloud-native-standards.md":
             "voir [ADR-0033](../adr/0033-oci-runtime-hooks.md) pour les hooks\n"},
            tree=(self.ADR,),
        )
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("docs/dev/fr-FR/cloud-native-standards.md:1", r.stderr)
        self.assertIn("resolves as ../../adr/0033-oci-runtime-hooks.md", r.stderr)

    def test_the_very_same_link_from_the_english_passes(self):
        """Proof the check is about depth and not about the ADR path itself."""
        r = run(
            {"docs/dev/cloud-native-standards.md":
             "see [ADR-0033](../adr/0033-oci-runtime-hooks.md) for the hooks\n"},
            tree=(self.ADR,),
        )
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("relative links resolve", r.stdout)

    def test_an_anchor_is_kept_on_the_suggested_fix(self):
        r = run(
            {"docs/dev/fr-FR/start-here.md":
             "[étape 6](../guia-vm-lab.md#passo-6--o-nas)\n"},
            tree=("docs/guia-vm-lab.md",),
        )
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("../../guia-vm-lab.md#passo-6--o-nas", r.stderr)

    def test_a_target_that_exists_nowhere_gets_no_invented_hint(self):
        r = run({"docs/dev/start-here.md": "[gone](../adr/0099-nope.md)\n"})
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        # The assertion is on the link's OWN line: the closing paragraph
        # explains what «resolves as» means, so matching the whole of stderr
        # would pass for the wrong reason.
        line, = [l for l in r.stderr.splitlines() if "0099-nope" in l]
        self.assertNotIn("resolves as", line)

    def test_a_link_to_a_directory_resolves(self):
        r = run({"docs/dev/start-here.md": "[the ADRs](../adr/)\n"},
                tree=(self.ADR,))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_an_in_page_anchor_is_not_a_relative_link(self):
        r = run({"docs/dev/start-here.md": "[below](#the-rules)\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_an_external_link_is_not_checked(self):
        r = run({"docs/dev/start-here.md": "[tokio](https://tokio.rs/guide)\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_dead_link_in_the_dated_record_is_left_alone(self):
        """Same exclusion as the path half: rewriting it would erase the record."""
        r = run({"docs/releases/v0.md": "[the comparison](../COMPARACAO.md)\n"})
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_a_declared_link_exception_passes(self):
        """Links and paths share one allow file, so there is one list to shrink."""
        r = run({"docs/dev/start-here.md": "[template](../adr/NNNN-title.md)\n"},
                allow="docs/dev/start-here.md\t../adr/NNNN-title.md\tplaceholder\n")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


class TheAllowFile(unittest.TestCase):
    PLACEHOLDER = "docs/dev/start-here.md\tdocs/adr/NNNN-title.md\tplaceholder\n"

    def test_a_declared_exception_passes(self):
        r = run({"docs/dev/start-here.md": "write `docs/adr/NNNN-title.md`\n"},
                allow=self.PLACEHOLDER)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("1 declared exceptions", r.stdout)

    def test_an_exception_matching_nothing_fails(self):
        """Debt posing as coverage: the list can only shrink."""
        r = run({"docs/dev/start-here.md": "nothing cited here\n"},
                allow=self.PLACEHOLDER)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("no longer match", r.stderr)

    def test_an_exception_is_scoped_to_its_file(self):
        """Declaring it once must not excuse the same path somewhere else."""
        r = run(
            {"docs/dev/start-here.md": "write `docs/adr/NNNN-title.md`\n",
             "docs/dev/crates.md": "also `docs/adr/NNNN-title.md`\n"},
            allow=self.PLACEHOLDER,
        )
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("docs/dev/crates.md", r.stderr)

    def test_an_exception_without_a_reason_is_refused(self):
        r = run({"docs/dev/start-here.md": "write `docs/adr/NNNN-title.md`\n"},
                allow="docs/dev/start-here.md\tdocs/adr/NNNN-title.md\t\n")
        self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("a reason", r.stdout + r.stderr)

    def test_comments_and_blank_lines_are_ignored(self):
        r = run({"docs/dev/start-here.md": "write `docs/adr/NNNN-title.md`\n"},
                allow="# a comment\n\n" + self.PLACEHOLDER)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)


class TheHappyPath(unittest.TestCase):
    def test_a_citation_that_exists_passes_and_is_counted(self):
        r = run({"docs/dev/crates.md": "`crates/contexts/delonix-compute/src/app/run.rs`\n"},
                tree=("crates/contexts/delonix-compute/src/app/run.rs",))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("1 source paths", r.stdout)

    def test_suggest_prints_a_line_ready_for_the_allow_file(self):
        """The third column is left blank on purpose: a reason is a human act."""
        r = run({"docs/dev/crates.md": "`crates/gone/src/lib.rs`\n"},
                args=("--suggest",))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertEqual(
            r.stdout.strip("\n"), "docs/dev/crates.md\tcrates/gone/src/lib.rs\t")

    def test_list_shows_every_citation_with_its_line(self):
        r = run({"docs/dev/crates.md": "\n`crates/contexts/c/src/app/run.rs`\n"},
                tree=("crates/contexts/c/src/app/run.rs",), args=("--list",))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("docs/dev/crates.md:2\tcrates/contexts/c/src/app/run.rs",
                      r.stdout)


if __name__ == "__main__":
    unittest.main()
