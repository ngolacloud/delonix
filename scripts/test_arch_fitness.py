#!/usr/bin/env python3
"""Unit tests for the `[workspace.package]` and the silent-test-skip rules of
`scripts/arch_fitness.py` —
stdlib `unittest`, no new dependency (same reasoning as `test_release_verify.py`).

The rule exists because of what the gate did NOT catch: `delonix-mgmt` said
`version = "0.1.0"` for two and a half months while the workspace walked to
4.5.0 (#704), and `inline_versions` only ever looked at DEPENDENCY versions.
These tests fix the decisions that make the rule worth having: a hand-written
value fails whichever key it is, `.workspace = true` passes, an OMITTED key is
not a failure, a member that writes a key the root does NOT declare is not this
gate's business, and a root with no `[workspace.package]` fails instead of
passing over every manifest.

The gate itself reads the real manifests through `cargo metadata`; these tests
feed it temporary ones, so they need no toolchain.

Run: python3 scripts/test_arch_fitness.py
"""
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import arch_fitness as g  # noqa: E402

SHARED = ["edition", "license", "repository", "version"]


class ConsumerMentions(unittest.TestCase):
    def test_a_consumer_name_in_logic_is_a_hit(self):
        self.assertEqual(g.consumer_hit('let who = "ngolacloud";'), "ngolacloud")
        self.assertIsNotNone(g.consumer_hit("# this engine is for the paas"))
        self.assertIsNotNone(g.consumer_hit("use delonix_paas::client;"))

    def test_the_consumer_name_in_a_hosting_url_is_allowed(self):
        self.assertIsNone(g.consumer_hit('repository = "https://github.com/ngolacloud/delonix"'))
        self.assertIsNone(g.consumer_hit("GHCR_IMAGE ?= ghcr.io/ngolacloud/delonix"))
        self.assertIsNone(g.consumer_hit("docs: https://ngolacloud.github.io/delonix/"))
        self.assertIsNone(g.consumer_hit(
            'option go_package = "github.com/ngolacloud/delonix/gen/go/delonix/node/v1;nodev1";'
        ))

    def test_a_hosting_url_does_not_whitewash_the_rest_of_the_line(self):
        # The name in logic still fails even if a hosting URL is also present.
        self.assertEqual(
            g.consumer_hit('// see github.com/ngolacloud/delonix — shaped for ngolacloud'),
            "ngolacloud",
        )

    def test_a_clean_line_is_not_a_hit(self):
        self.assertIsNone(g.consumer_hit('let name = "delonix";'))


class WorkspacePackageFields(unittest.TestCase):
    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.tmp = Path(self._td.name)

    def tearDown(self):
        self._td.cleanup()

    def pkgs(self, **manifests: str) -> dict[str, dict]:
        """A fake `cargo metadata` over manifests written to a temp directory."""
        out = {}
        for name, body in manifests.items():
            crate = self.tmp / name
            crate.mkdir(exist_ok=True)
            manifest = crate / "Cargo.toml"
            manifest.write_text(body, encoding="utf-8")
            out[name] = {"manifest_path": str(manifest)}
        return out

    def test_a_hand_written_value_fails_for_every_shared_key(self):
        for key, value in (
            ("version", '"0.1.0"'),
            ("edition", '"2021"'),
            ("license", '"Apache-2.0"'),
            ("repository", '"https://example.invalid/x"'),
        ):
            with self.subTest(key=key):
                pkgs = self.pkgs(crate=f'[package]\nname = "crate"\n{key} = {value}\n')
                (only,) = g.inline_package_fields(pkgs, SHARED)
                self.assertIn(f"[package] {key} =", only)
                self.assertIn(f"`{key}.workspace = true`", only, "the failure has to say the fix")

    def test_a_value_that_matches_the_root_today_still_fails(self):
        """The drift is silent by construction: a copy is the root's value FROZEN.

        `delonix-mgmt` was born with `version = "0.1.0"` on the very day the
        workspace was at 0.1.0 — passing it because it happens to agree is how
        the next two and a half months of drift start.
        """
        pkgs = self.pkgs(crate='[package]\nname = "crate"\nedition = "2021"\n')
        self.assertTrue(g.inline_package_fields(pkgs, ["edition"]))

    def test_workspace_true_passes(self):
        body = (
            '[package]\nname = "crate"\nversion.workspace = true\n'
            "edition.workspace = true\nlicense.workspace = true\nrepository.workspace = true\n"
        )
        self.assertEqual(g.inline_package_fields(self.pkgs(crate=body), SHARED), [])

    def test_an_omitted_key_is_not_a_failure(self):
        """9 of the 29 crates do not declare `repository`, and that stays fine.

        The rule is about WHERE a value lives, not about forcing every manifest
        to carry every field.
        """
        pkgs = self.pkgs(crate='[package]\nname = "crate"\nversion.workspace = true\n')
        self.assertEqual(g.inline_package_fields(pkgs, SHARED), [])

    def test_a_key_the_root_does_not_share_is_not_this_gates_business(self):
        pkgs = self.pkgs(crate='[package]\nname = "crate"\ndescription = "mine alone"\n')
        self.assertEqual(g.inline_package_fields(pkgs, SHARED), [])

    def test_every_member_is_looked_at_not_just_the_first(self):
        pkgs = self.pkgs(
            good='[package]\nname = "good"\nversion.workspace = true\n',
            bad='[package]\nname = "bad"\nversion = "9.9.9"\n',
        )
        (only,) = g.inline_package_fields(pkgs, SHARED)
        self.assertTrue(only.startswith("bad: "), only)

    def test_a_root_with_no_shared_keys_fails_instead_of_guarding_nothing(self):
        pkgs = self.pkgs(crate='[package]\nname = "crate"\nversion = "0.1.0"\n')
        (only,) = g.inline_package_fields(pkgs, [])
        self.assertIn("guards nothing", only)

    def test_the_real_root_still_declares_the_four_keys(self):
        """If the root stops sharing one, this gate quietly stops guarding it."""
        self.assertEqual(g.shared_package_keys(), SHARED)


class SilentTestSkips(unittest.TestCase):
    """The B-66 rule: an integration test that returns is a `passed` that ran nothing.

    Measured before the rule: 33 early returns in 23 live tests (Proxmox,
    PowerDNS, libvirt, Cloud Hypervisor, the VM providers, the cgroup parent),
    each reported as `passed` by every `cargo test --workspace` that had no
    target. The fix is `#[ignore = "needs ..."]` plus a failure naming what is
    missing; these tests fix what the gate must and must not count.
    """

    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.root = Path(self._td.name)

    def tearDown(self):
        self._td.cleanup()

    def judge(self, body: str, name: str = "live.rs") -> list[str]:
        f = self.root / "crates" / "x" / "tests" / name
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(body, encoding="utf-8")
        return g.silent_test_skips([f], root=self.root)

    def test_a_let_else_return_on_a_missing_variable_fails(self):
        (only,) = self.judge(
            '#[ignore = "needs X: cargo test -- --ignored"]\n#[test]\nfn t() {\n'
            '    let Ok(url) = std::env::var("X") else {\n        return;\n    };\n'
            "    assert!(!url.is_empty());\n}\n"
        )
        self.assertIn("crates/x/tests/live.rs:3: t has 1 early return", only)

    def test_an_early_ok_return_fails_too(self):
        (only,) = self.judge(
            "#[test]\nfn t() -> Result<(), String> {\n    if true {\n        return Ok(());\n    }\n"
            "    Ok(())\n}\n",
            name="other.rs",
        )
        self.assertIn("early return", only)

    def test_a_failure_naming_the_variable_passes(self):
        self.assertEqual(
            self.judge(
                '#[test]\n#[ignore = "needs X: cargo test -- --ignored"]\nfn t() {\n'
                '    let url = std::env::var("X").expect("X must be set");\n'
                "    assert!(!url.is_empty());\n}\n"
            ),
            [],
        )

    def test_a_return_outside_a_test_body_is_not_counted(self):
        """A `Drop` or a helper may return; only a TEST that returns passes empty."""
        self.assertEqual(
            self.judge(
                "struct G(bool);\nimpl Drop for G {\n    fn drop(&mut self) {\n"
                "        if !self.0 {\n            return;\n        }\n    }\n}\n"
                "fn helper() -> Option<u8> {\n    return None;\n}\n"
                '#[ignore = "needs X: cmd"]\n#[test]\nfn t() {\n    let _ = helper();\n}\n'
            ),
            [],
        )

    def test_a_return_in_a_comment_or_a_string_is_not_counted(self):
        self.assertEqual(
            self.judge(
                '#[ignore = "needs X: cmd"]\n#[test]\nfn t() {\n'
                "    // return; was the old shape\n"
                '    let s = "} return; {";\n'
                '    let r = r#"return;"#;\n'
                "    let c = '}';\n"
                "    /* return; */\n"
                "    assert!(!s.is_empty() && !r.is_empty() && c == '}');\n}\n"
            ),
            [],
        )

    def test_the_body_ends_at_its_own_closing_brace(self):
        """A test after the bad one is judged on its own, and a good one is not blamed."""
        problems = self.judge(
            '#[ignore = "needs X: cmd"]\n#[test]\nfn good() {\n    if true {\n        let _ = 1;\n    }\n}\n'
            '#[ignore = "needs X: cmd"]\n#[test]\nfn bad() {\n    return;\n}\n'
        )
        self.assertEqual(len(problems), 1)
        self.assertIn(": bad has 1 early return", problems[0])

    def test_a_bare_ignore_in_a_live_file_fails(self):
        (only,) = self.judge("#[test]\n#[ignore]\nfn t() {\n    assert!(true);\n}\n")
        self.assertIn("t is #[ignore] without a reason", only)

    def test_an_empty_reason_is_no_reason(self):
        (only,) = self.judge('#[ignore = " "]\n#[test]\nfn t() {\n    assert!(true);\n}\n')
        self.assertIn("without a reason", only)

    def test_a_bare_ignore_outside_a_live_file_is_not_this_rules_business(self):
        self.assertEqual(
            self.judge("#[test]\n#[ignore]\nfn t() {\n    assert!(true);\n}\n", name="slow.rs"),
            [],
        )

    def test_the_gate_reads_the_live_files_of_the_real_tree(self):
        """If the walk stops finding them, the rule guards nothing and reads as green."""
        found = {f.relative_to(g.ROOT).as_posix() for f in g.integration_test_files()}
        for live in (
            "crates/providers/delonix-provider-proxmox/tests/live.rs",
            "crates/providers/delonix-provider-powerdns/tests/live.rs",
            "crates/adapters/delonix-linux/tests/cgroup_parent.rs",
        ):
            self.assertIn(live, found)
        proxmox = (g.ROOT / "crates/providers/delonix-provider-proxmox/tests/live.rs").read_text(encoding="utf-8")
        self.assertGreaterEqual(len(g.test_functions(proxmox)), 42)


def _pkg(name, deps):
    """A cargo-metadata package with normal dependencies, for the C1 rules."""
    return {"name": name, "dependencies": [{"name": d, "kind": None} for d in deps]}


class C1RestructuringRules(unittest.TestCase):
    """The C1 ratchets and rules of the R5 restructuring (ADR-0040 R0 amendment)."""

    def test_the_part_d_map_covers_every_cmd_module(self):
        """A cmd module with no Part D destination, or a destination for a module
        that no longer exists, is a coverage failure — the map cannot drift."""
        _, bad = g.cli_destination_map()
        self.assertEqual(bad, [], "Part D map out of sync with cmd/ — fix CLI_DESTINATION")

    def test_every_context_destination_is_a_known_context(self):
        for dest in g.CONTEXT_DESTINATIONS:
            self.assertTrue(dest.startswith("delonix-"), dest)

    def test_interface_depending_on_an_adapter_is_counted(self):
        pkgs = {
            "delonix-cri": _pkg("delonix-cri", ["delonix-linux", "delonix-compute"]),
            "delonix-linux": _pkg("delonix-linux", []),
            "delonix-compute": _pkg("delonix-compute", []),
        }
        n, where = g.interface_mechanism_deps(pkgs)
        self.assertEqual(n, 1)
        self.assertIn("delonix-cri -> delonix-linux (adapter)", where)

    def test_cross_cutting_telemetry_adapter_is_exempt(self):
        """Metrics/tracing is a concern every layer emits into, not a composable
        mechanism — like the host adapter, an interface→`delonix-telemetry` edge
        does not count (CROSS_CUTTING_ADAPTERS)."""
        pkgs = {
            "delonix-cri": _pkg("delonix-cri", ["delonix-telemetry", "delonix-linux"]),
            "delonix-telemetry": _pkg("delonix-telemetry", []),
            "delonix-linux": _pkg("delonix-linux", []),
        }
        n, where = g.interface_mechanism_deps(pkgs)
        self.assertEqual(n, 1, "only the linux edge counts; telemetry is exempt")
        self.assertNotIn("delonix-cri -> delonix-telemetry (adapter)", where)

    def test_a_provider_namer_outside_the_engine_is_counted_but_the_engine_is_not(self):
        pkgs = {
            "delonix-engine": _pkg("delonix-engine", ["delonix-provider-proxmox"]),
            "delonix-node-api": _pkg("delonix-node-api", ["delonix-provider-proxmox"]),
        }
        n, where = g.provider_namers(pkgs)
        self.assertEqual(n, 1)
        self.assertEqual(where, ["delonix-node-api -> delonix-provider-proxmox"])

    def test_an_inter_context_edge_outside_a3_fails_and_an_allowed_one_does_not(self):
        pkgs = {
            # networking may depend on no other context — a violation
            "delonix-networking": _pkg("delonix-networking", ["delonix-compute"]),
            # gateway → networking is allowed by A3 — not a violation
            "delonix-gateway": _pkg("delonix-gateway", ["delonix-networking"]),
            "delonix-compute": _pkg("delonix-compute", []),
        }
        # the layer table must know these names for the LAYERS.get(...) == CONTEXT guard
        saved = dict(g.LAYERS)
        g.LAYERS["delonix-gateway"] = g.CONTEXT
        try:
            n, where = g.inter_context_violations(pkgs)
        finally:
            g.LAYERS.clear()
            g.LAYERS.update(saved)
        self.assertEqual(n, 1)
        self.assertEqual(where, ["delonix-networking -> delonix-compute (not in A3)"])

    def test_oversize_without_a_plan_fails_and_a_stale_allowlist_entry_fails(self):
        over = g.oversize_crates({"delonix-huge": g.SIZE_LIMIT + 1})
        self.assertTrue(any("no ADR/split plan" in b for b in over))
        # every allowlisted crate pretending to be small = stale entries
        small = g.oversize_crates({name: 10 for name in g.OVERSIZE_ALLOWLIST})
        self.assertEqual(len(small), len(g.OVERSIZE_ALLOWLIST))
        self.assertTrue(all("remove it" in b for b in small))

    def test_an_allowlisted_oversize_crate_passes(self):
        # every allowlist entry genuinely oversize -> no failure
        lines = {name: g.SIZE_LIMIT + 5000 for name in g.OVERSIZE_ALLOWLIST}
        self.assertEqual(g.oversize_crates(lines), [])

    def test_domain_app_refs_are_all_in_compute_and_match_the_baseline(self):
        """The C1 #2b ratchet: a pure domain module may still point the wrong way
        (compute's domain uses value types stranded in app/record). The other five
        contexts are clean — if that stops being true, the ratchet must move, not
        the count drift unseen."""
        import json
        n, where = g.domain_app_refs()
        self.assertEqual(n, len(where))
        self.assertTrue(all("delonix-compute" in w for w in where),
                        f"a non-compute domain->app ref appeared: {where}")
        base = json.loads(g.BASELINE.read_text(encoding="utf-8"))
        self.assertEqual(n, base["domain_app_refs"], "ratchet drifted without a baseline move")

    def test_bins_live_under_bins(self):
        import pathlib
        pkgs = {
            "delonix-bin": {"manifest_path": str(g.ROOT / "bins/delonix/Cargo.toml"), "dependencies": []},
            "delonix-compute": {"manifest_path": str(g.ROOT / "crates/contexts/delonix-compute/Cargo.toml"), "dependencies": []},
        }
        n, names = g.bin_crates(pkgs)
        self.assertEqual(n, 1)
        self.assertEqual(names, ["delonix-bin"])


class CodeOnly(unittest.TestCase):
    """The comment filter behind `COMMENT_BLIND` (2026-11-22). It exists because
    `raw_error_variant_matches` read 1 when its only hit was the sentence in
    `cmd/util.rs` explaining why the code must NOT do what the pattern matches."""

    def test_a_whole_line_comment_is_blanked(self):
        self.assertEqual(g.code_only("  // matches!(e, Error::NotFound(_))"), "")

    def test_real_code_survives(self):
        src = "let x = current_exe();"
        self.assertEqual(g.code_only(src), src)

    def test_a_trailing_comment_keeps_the_code_before_it(self):
        src = "let x = current_exe(); // the host path, before any rootfs"
        self.assertEqual(g.code_only(src), src)

    def test_line_count_is_preserved(self):
        self.assertEqual(len(g.code_only("a\n// b\nc").splitlines()), 3)

    def test_a_url_inside_a_string_is_not_a_comment(self):
        src = 'let u = "https://example.test/x";'
        self.assertEqual(g.code_only(src), src)

    def test_the_two_blind_patterns_stop_seeing_the_sentence(self):
        """Named one by one on purpose. The first version of this test looped
        over `COMMENT_BLIND`, and an empty tuple made it assert NOTHING: with
        the fix reverted the 40 tests stayed green while the gate itself went
        red. A test that can encode the bug is the trap this repo records."""
        sentence = "// never `matches!(e, Error::NotFound(_))`, ask current_exe()"
        for pattern in (g.RAW_VARIANT_MATCH, g.SELF_EXEC):
            self.assertIn(pattern, g.COMMENT_BLIND, "the gate has to be blind here")
            self.assertTrue(pattern.search(sentence), "the pattern must match the prose")
            self.assertFalse(pattern.search(g.code_only(sentence)))

    def test_the_sighted_patterns_are_left_alone(self):
        """PRINTS and ENV_WRITES are deliberately NOT filtered — the decision is
        measured in the comment beside `COMMENT_BLIND`, so pin it here too."""
        self.assertNotIn(g.PRINTS, g.COMMENT_BLIND)
        self.assertNotIn(g.ENV_WRITES, g.COMMENT_BLIND)

    def test_a_live_violation_is_still_counted(self):
        """The filter must not blind the gate: real code still reads as debt."""
        code = "if let Err(Error::NotFound(_)) = r { return; }"
        self.assertTrue(g.RAW_VARIANT_MATCH.search(g.code_only(code)))


class GranularRatchet(unittest.TestCase):
    """`GRANULARITY` and `ratchet_verdict` (2026-12-06). The reason is measured:
    every one of the last 60 commits on `develop` rewrote `scripts/arch_baseline.json`,
    because `cli_context_lines` is a SIZE (~139 000 lines) and any line added to or
    removed from `bins/delonix/src/cmd` moved it. A versioned file that every branch
    rewrites is a guaranteed conflict between any two open branches, and that is what
    it became. Recording it in blocks of 500 keeps the ceiling and loses the churn.

    What must NOT be lost with the churn: the debt cannot grow, and paying a whole
    block must still force the ceiling down. Each of those is a test below, and so is
    the failure mode that would quietly undo the whole thing — a baseline written by
    hand instead of by `--update`."""

    def test_a_counting_ratchet_still_demands_the_exact_value(self):
        """Grain 1 is the default and it is the OLD behaviour, unchanged: for a count
        of violations every unit is a thing to remove, so slack there would be absurd."""
        self.assertNotIn("library_prints", g.GRANULARITY)
        self.assertTrue(g.ratchet_verdict("library_prints", 121, 121)[0])
        self.assertFalse(g.ratchet_verdict("library_prints", 122, 121)[0])
        self.assertFalse(g.ratchet_verdict("library_prints", 120, 121)[0])

    def test_the_size_ratchet_is_recorded_in_blocks_of_500(self):
        self.assertEqual(g.GRANULARITY["cli_context_lines"], 500)
        self.assertEqual(g.ceiling("cli_context_lines", 139_123), 139_500)
        self.assertEqual(g.ceiling("cli_context_lines", 139_500), 139_500)
        self.assertEqual(g.ceiling("cli_context_lines", 139_501), 140_000)

    def test_a_value_under_the_ceiling_passes_and_names_the_headroom(self):
        """This is the whole point: 139 123 against a ceiling of 139 500 is green, so
        the commit that measured it does not touch the baseline file at all."""
        ok, line = g.ratchet_verdict("cli_context_lines", 139_123, 139_500)
        self.assertTrue(ok)
        self.assertIn("headroom 377", line)

    def test_crossing_the_ceiling_still_fails(self):
        """The slack is headroom, not an amnesty. 500 lines in and the gate is red."""
        ok, line = g.ratchet_verdict("cli_context_lines", 139_501, 139_500)
        self.assertFalse(ok)
        self.assertIn("new debt entered", line)

    def test_paying_a_whole_block_still_forces_the_ceiling_down(self):
        """`<=` on its own would let the debt read as green forever — the docstring's
        own objection to a `<=` gate. At the grain it still cannot: one full block
        paid and the baseline must be lowered in the same commit."""
        self.assertTrue(g.ratchet_verdict("cli_context_lines", 139_001, 139_500)[0])
        ok, line = g.ratchet_verdict("cli_context_lines", 139_000, 139_500)
        self.assertFalse(ok)
        self.assertIn("debt was paid", line)

    def test_a_hand_written_baseline_fails_instead_of_decaying_quietly(self):
        """The failure mode this gate exists for. Resolve a merge conflict by typing
        the measured value and the grain is gone: the file churns on every commit
        again and nobody can say when it started. So an off-grid ceiling is a FAILURE,
        even when the value under it would otherwise be fine."""
        ok, line = g.ratchet_verdict("cli_context_lines", 139_123, 139_123)
        self.assertFalse(ok)
        self.assertIn("not a multiple of 500", line)

    def test_the_real_baseline_on_disk_is_on_the_grid(self):
        """The check above reaches the committed file too, not only a fixture."""
        import json
        base = json.loads(g.BASELINE.read_text(encoding="utf-8"))
        for name, grain in g.GRANULARITY.items():
            self.assertIn(name, base, "a grain for a ratchet the baseline does not hold")
            self.assertEqual(base[name] % grain, 0, f"{name}={base[name]} is off the grid")

    def test_update_banks_the_ceiling_and_not_the_measurement(self):
        """`--update` is the only writer; if it wrote the raw value the grain would
        last exactly one commit."""
        self.assertEqual(
            {k: g.ceiling(k, v) for k, v in {"cli_context_lines": 139_123, "env_writes": 25}.items()},
            {"cli_context_lines": 139_500, "env_writes": 25},
        )


class ReportResolution(unittest.TestCase):
    """`arch_report.loc` (2026-12-06). `reports/architecture.md` is versioned and
    `--check` is a gate, so every branch regenerates it. At one-line resolution the
    percentage column moved on ANY edit to ANY crate, which made this file the second
    guaranteed conflict beside the baseline."""

    def setUp(self):
        import arch_report
        self.r = arch_report

    def test_a_line_count_is_rounded_to_the_nearest_hundred(self):
        self.assertEqual(self.r.loc(12_340), "12,300")
        self.assertEqual(self.r.loc(12_360), "12,400")
        self.assertEqual(self.r.loc(12_350), "12,400")

    def test_a_small_crate_does_not_round_to_zero(self):
        """40 lines shown as `0` would read as "this crate is empty"."""
        self.assertEqual(self.r.loc(40), "100")
        self.assertEqual(self.r.loc(0), "0")

    def test_the_percentage_column_is_gone(self):
        """It was the single most volatile number in the file: a share changes when
        any crate anywhere changes, so no branch could leave it alone."""
        self.assertNotIn("Share", self.r.render())
        self.assertNotIn("| 100% |", self.r.render())


class UnsafeForbid(unittest.TestCase):
    """`missing_unsafe_forbid` (2026-12-19). A crate with no `unsafe` declares
    `#![forbid(unsafe_code)]` at every root, so the first block cannot enter
    without an edit to that root. The rule reads code, not prose."""

    def setUp(self):
        self._td = tempfile.TemporaryDirectory()
        self.tmp = Path(self._td.name)

    def tearDown(self):
        self._td.cleanup()

    def crate(self, name, files, kinds=(("lib", "src/lib.rs"),)):
        """A fake `cargo metadata` package: `files` maps a path under the crate to
        its text, `kinds` lists (target kind, root path) pairs."""
        d = self.tmp / name
        for rel, text in files.items():
            (d / rel).parent.mkdir(parents=True, exist_ok=True)
            (d / rel).write_text(text, encoding="utf-8")
        return {
            "manifest_path": str(d / "Cargo.toml"),
            "targets": [{"kind": [k], "src_path": str(d / p)} for k, p in kinds],
        }

    def check(self, **pkgs):
        return g.missing_unsafe_forbid(pkgs, root=self.tmp)

    def test_a_crate_with_no_unsafe_and_no_forbid_fails_at_its_root(self):
        bad = self.check(a=self.crate("a", {"src/lib.rs": "//! A.\n\npub fn f() {}\n"}))
        self.assertEqual(len(bad), 1)
        self.assertTrue(bad[0].startswith("a/src/lib.rs: a has no `unsafe`"), bad[0])

    def test_the_forbid_at_the_root_passes(self):
        lib = "//! A.\n\n#![forbid(unsafe_code)]\n\npub fn f() {}\n"
        self.assertEqual(self.check(a=self.crate("a", {"src/lib.rs": lib})), [])

    def test_a_crate_with_unsafe_in_any_module_is_not_asked(self):
        """`forbid` would not compile there; the clippy SAFETY lint covers it."""
        files = {
            "src/lib.rs": "mod sys;\n",
            "src/sys.rs": "// SAFETY: getpid has no preconditions.\n"
                          "pub fn p() -> i32 { unsafe { libc::getpid() } }\n",
        }
        self.assertEqual(self.check(a=self.crate("a", files)), [])

    def test_the_word_in_a_comment_or_a_string_does_not_exempt_a_crate(self):
        """Measured: `delonix-scanner`, `delonix-model` and `delonix-compute` say
        "unsafe" only in prose, and all three must still forbid it."""
        lib = ("//! Flags unsafe deserialization.\n\n"
               "/* unsafe { } */\n"
               'pub const M: &str = "unsafe live-mount path";\n')
        bad = self.check(a=self.crate("a", {"src/lib.rs": lib}))
        self.assertEqual(len(bad), 1)
        self.assertTrue(bad[0].startswith("a/src/lib.rs:"), bad[0])

    def test_a_forbid_written_in_a_comment_does_not_count(self):
        lib = "//! A.\n\n// #![forbid(unsafe_code)]\npub fn f() {}\n"
        self.assertEqual(len(self.check(a=self.crate("a", {"src/lib.rs": lib}))), 1)

    def test_an_allow_or_a_deny_is_not_a_forbid(self):
        """Only `forbid` cannot be lowered by an `allow` further down."""
        for attr in ("#![deny(unsafe_code)]", "#![allow(unsafe_code)]"):
            lib = f"//! A.\n\n{attr}\npub fn f() {{}}\n"
            self.assertEqual(len(self.check(a=self.crate("a", {"src/lib.rs": lib}))), 1, attr)

    def test_every_product_root_is_checked_and_test_targets_are_not(self):
        """A lib and a bin of the same package are two crates: each needs the line.
        A `tests/` target is a crate of its own, outside the product."""
        files = {
            "src/lib.rs": "#![forbid(unsafe_code)]\npub fn f() {}\n",
            "src/main.rs": "fn main() {}\n",
            "tests/t.rs": "fn t() {}\n",
        }
        kinds = (("lib", "src/lib.rs"), ("bin", "src/main.rs"), ("test", "tests/t.rs"))
        bad = self.check(a=self.crate("a", files, kinds))
        self.assertEqual(len(bad), 1)
        self.assertTrue(bad[0].startswith("a/src/main.rs:"), bad[0])

    def test_unsafe_only_in_an_integration_test_does_not_exempt_the_crate(self):
        """Measured: `delonix-node-api-bin` has an `unsafe` block in `tests/` and none
        in `src/`, so its `main.rs` still forbids it."""
        files = {
            "src/main.rs": "fn main() {}\n",
            "tests/t.rs": "fn t() { unsafe { libc::getpid(); } }\n",
        }
        bad = self.check(a=self.crate("a", files, (("bin", "src/main.rs"),)))
        self.assertEqual(len(bad), 1)
        self.assertTrue(bad[0].startswith("a/src/main.rs:"), bad[0])


if __name__ == "__main__":
    unittest.main()
