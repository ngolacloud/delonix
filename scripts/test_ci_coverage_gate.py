#!/usr/bin/env python3
"""Tests for `scripts/ci_coverage_gate.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

This gate's whole value is that it fails CLOSED: a new CI job, or a gate script
CI runs that nothing local runs, must stop the build rather than pass quietly —
because passing quietly is what happened for nine scripts until 2026-12-05, and
the only way anyone found out was a red pull request.

So the cases that matter are the refusals, and each asserts on the line that
NAMES the offending job or script, not merely that something failed. A gate that
fails for the wrong reason still shows red, and red for the wrong reason is how
the previous comment stayed wrong for months.

`the_real_tree_passes` is the last case on purpose: everything above it proves
the gate can say no, so its yes means something.
"""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent

CI_HEAD = """name: CI

on:
  push:
    branches: [main, develop]
  pull_request:

jobs:
"""

JOB_A = """  alpha:
    name: alpha
    runs-on: ubuntu-latest
    steps:
      - run: python3 scripts/alpha_gate.py
"""

JOB_B = """  beta:
    name: beta
    runs-on: ubuntu-latest
    steps:
      - run: python3 scripts/beta_gate.py
"""

MK = """gates: ## gates
\tpython3 scripts/alpha_gate.py

test: ## test
\tcargo test
"""

WHY = "needs the release binary, which `make gates` deliberately does not build."


def load(root: Path, ci: str, mk: str, jobs: dict, not_local: dict):
    spec = importlib.util.spec_from_file_location("ccg", HERE / "ci_coverage_gate.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    wf = root / ".github" / "workflows"
    wf.mkdir(parents=True, exist_ok=True)
    (wf / "ci.yml").write_text(ci, encoding="utf-8")
    (root / "Makefile").write_text(mk, encoding="utf-8")
    mod.ROOT = root
    mod.CI = wf / "ci.yml"
    mod.MAKEFILE = root / "Makefile"
    mod.JOBS = jobs
    mod.SCRIPTS_NOT_LOCAL = not_local
    return mod


class Gate(unittest.TestCase):
    def gate(self, ci=CI_HEAD + JOB_A, mk=MK, jobs=None, not_local=None):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return load(
            Path(tmp.name),
            ci,
            mk,
            {"alpha": "make gates"} if jobs is None else jobs,
            {} if not_local is None else not_local,
        )

    # ---- it reads the file it claims to read -------------------------------
    def test_it_finds_every_job(self):
        g = self.gate(ci=CI_HEAD + JOB_A + "\n" + JOB_B, jobs={"alpha": "make gates", "beta": "make test"})
        self.assertEqual(g.ci_jobs(), ["alpha", "beta"])

    def test_a_job_name_inside_a_step_is_not_mistaken_for_a_job(self):
        ci = CI_HEAD + JOB_A + "      - name: not-a-job\n        run: echo hi\n"
        g = self.gate(ci=ci)
        self.assertEqual(g.ci_jobs(), ["alpha"])

    def test_it_attributes_each_script_to_its_job(self):
        g = self.gate(ci=CI_HEAD + JOB_A + "\n" + JOB_B, jobs={"alpha": "make gates", "beta": "make test"})
        self.assertEqual(g.ci_scripts()["beta_gate.py"], {"beta"})

    # ---- the refusals ------------------------------------------------------
    def test_an_undeclared_job_is_refused_by_name(self):
        g = self.gate(ci=CI_HEAD + JOB_A + "\n" + JOB_B)
        bad = g.check()
        self.assertTrue(any("`beta`" in b and "no entry in JOBS" in b for b in bad), bad)

    def test_a_job_the_workflow_dropped_is_refused_as_a_dead_entry(self):
        g = self.gate(jobs={"alpha": "make gates", "gamma": "make test"})
        self.assertTrue(any("`gamma`" in b and "no longer has" in b for b in g.check()))

    def test_a_make_target_that_does_not_exist_is_refused(self):
        g = self.gate(jobs={"alpha": "make imaginario"})
        self.assertTrue(any("make imaginario" in b for b in g.check()))

    def test_a_none_without_a_real_reason_is_refused(self):
        g = self.gate(jobs={"alpha": "none: porque"})
        self.assertTrue(any("no real reason" in b for b in g.check()))

    def test_a_malformed_coverage_value_is_refused(self):
        g = self.gate(jobs={"alpha": "corro-isto-a-mao"})
        self.assertTrue(any("neither" in b for b in g.check()))

    def test_a_ci_script_no_local_target_runs_is_refused_by_name(self):
        """The nine-script drift of 2026-12-05, in one case."""
        g = self.gate(ci=CI_HEAD + JOB_A + "\n" + JOB_B, jobs={"alpha": "make gates", "beta": "make test"})
        bad = g.check()
        self.assertTrue(any("scripts/beta_gate.py" in b and "no local target" in b for b in bad), bad)

    def test_declaring_it_un_runnable_with_a_reason_is_accepted(self):
        g = self.gate(
            ci=CI_HEAD + JOB_A + "\n" + JOB_B,
            jobs={"alpha": "make gates", "beta": "make test"},
            not_local={"beta_gate.py": WHY},
        )
        self.assertEqual(g.check(), [])

    def test_a_declaration_contradicted_by_the_makefile_is_refused(self):
        g = self.gate(not_local={"alpha_gate.py": WHY})
        self.assertTrue(any("delete the declaration" in b for b in g.check()))

    def test_a_declaration_ci_no_longer_backs_is_refused(self):
        g = self.gate(not_local={"desaparecido_gate.py": WHY})
        self.assertTrue(any("desaparecido_gate.py" in b and "remove it" in b for b in g.check()))

    def test_a_declaration_with_no_real_reason_is_refused(self):
        g = self.gate(
            ci=CI_HEAD + JOB_A + "\n" + JOB_B,
            jobs={"alpha": "make gates", "beta": "make test"},
            not_local={"beta_gate.py": "porque"},
        )
        self.assertTrue(any("no real reason" in b for b in g.check()))

    # ---- the Makefile says what it does ------------------------------------
    def test_a_target_defined_twice_is_refused(self):
        """`make` takes the last recipe and warns on stderr; `make help` lists
        both. The gate's own author shipped this exact defect on 2026-12-05."""
        g = self.gate(mk=MK + "\ngates: ## again\n\techo oi\n")
        self.assertTrue(any("`gates:` 2 times" in b for b in g.check()), g.check())

    def test_a_variable_assignment_is_not_mistaken_for_a_target(self):
        """`CARGO:=cargo` has a colon after a bare name; without the lookahead a
        JOBS entry could name a variable and the gate would call it a target."""
        g = self.gate(mk="CARGO:=cargo\n" + MK)
        self.assertNotIn("CARGO", g.make_targets())
        self.assertEqual(g.check(), [])

    def test_a_repeated_variable_assignment_is_not_a_duplicate_target(self):
        g = self.gate(mk="CARGO:=cargo\nCARGO:=cargo2\n" + MK)
        self.assertEqual(g.duplicate_targets(), [])

    # ---- the glob the gate-tests target uses -------------------------------
    def test_the_test_glob_covers_every_gate_test(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / "scripts").mkdir()
        (root / "scripts" / "test_um.py").write_text("", encoding="utf-8")
        ci = CI_HEAD + """  st:
    name: st
    runs-on: ubuntu-latest
    steps:
      - run: python3 scripts/test_um.py
"""
        mk = "gate-tests: ## x\n\tfor f in scripts/test_*.py; do python3 $$f; done\n"
        g = load(root, ci, mk, {"st": "make gate-tests"}, {})
        self.assertEqual(g.locally_run_scripts().get("test_um.py"), "gate-tests")
        self.assertEqual(g.check(), [])

    # ---- and only then, the tree it actually guards ------------------------
    def test_the_real_tree_passes(self):
        spec = importlib.util.spec_from_file_location("ccg_real", HERE / "ci_coverage_gate.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertEqual(mod.check(), [])


if __name__ == "__main__":
    unittest.main(verbosity=0)
