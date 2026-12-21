#!/usr/bin/env python3
"""Tests for `scripts/folhas_gate.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

Each case here exists because the gate can be wrong in that exact way and still
print a confident number — which is the failure this whole instrument was built
to stop. The first version of it went green over a table that was missing a
whole surface, because it only ever iterated the table and never the code.

The decisive ones are `a_leaf_the_code_has_and_the_table_lacks_fails` and
`a_cli_leaf_the_trace_proves_cannot_be_demoted_by_the_table`: the first is the
fail-closed property (a new MCP tool or node RPC cannot land unclassified), the
second is what stops the table from being the thing that decides whether the CLI
is covered. The trace decides; the table may only agree.
"""

from __future__ import annotations

import importlib.util
import json
import re
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(root: Path, *, node: bool = False):
    """Load the gate with every path it reads pointed into a temp tree."""
    spec = importlib.util.spec_from_file_location("fg", HERE / "folhas_gate.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    mod.REPO = root
    mod.TABLE = root / "folhas.tsv"
    mod.BASELINE = root / "folhas_baseline.json"
    mod.CLI_BASELINE = root / "cli_baseline.tsv"
    mod.CLI_TRACE = root / "cli_exec_trace.tsv"
    mod.INVENTORY = root / "folhas-inventario.md"

    # Only two surfaces in the fixture: enough to prove every rule, and a
    # fixture that mirrored all six would be a second copy of the real tree.
    mod.SURFACES = {
        "cli": mod.cli_leaves,
        "mcp": lambda: ["runtime.info", "logs.query"],
    }

    # node-api is the third surface whose CLASS is derived from the code and
    # not read off the table, so it needs its two sources in the fixture too.
    # Off by default: the surfaces above prove every rule that does not read
    # them, and adding node-api rows to each of those tables would say nothing.
    if node:
        mod.NODE_PROTO_DIR = root / "proto"
        mod.NODE_SERVICE_RS = root / "service.rs"
        mod.SURFACES["node-api"] = mod.node_rpcs
    return mod


# The counts the GOOD table below measures: cli 2 leaves (1 A, 1 E), mcp 2 (1 B, 1 C).
# The `total` row adds that column up, and its ABSENCE is a failure — it was the
# one line of the real table nothing compared, and it had drifted four columns.
INVENTORY_OK = """\
<!-- folhas:counts:begin -->
| superficie | folhas | A | B | C | D | E | fonte |
|---|---|---|---|---|---|---|---|
| cli | **2** | 1 | 0 | 0 | 0 | 1 | x |
| mcp | **2** | 0 | 1 | 1 | 0 | 0 | x |
| **total** | **4** | **1** | **1** | **1** | **0** | **1** | — |
<!-- folhas:counts:end -->
"""


# What the fixture's own cli_baseline.tsv and trace say, as section 1 prints it.
CLI_OK = """
<!-- folhas:cli:begin -->
| CLI leaves | n |
|---|---:|
| all | **2** |
| class `=` (keeps its spelling) | 1 |
| class `~` (changes spelling) | 1 |
| class `→` (moves elsewhere) | 0 |
| class `!` (removed) | 0 |
| invoked under assertion | **1** |
<!-- folhas:cli:end -->
"""


# Two RPCs in two services, both registered, one of them answering `unserved`.
# Small on purpose: what the check reads is the registration line and the
# handler body, so the fixture carries those two shapes and nothing else.
NODE_PROTO = """\
service ImageService {
  rpc PullImage (PullImageRequest) returns (PullImageResponse);
}

service ConsoleService {
  rpc Console (ConsoleRequest) returns (ConsoleResponse);
}
"""

NODE_SERVICE_SRC = """\
pub fn router_with(svc: Svc) -> Router {
    Router::new()
        .add_service(ImageServiceServer::<Svc>::NAME)
        .add_service(ConsoleServiceServer::<Svc>::NAME)
}

impl ImageService for Svc {
    async fn pull_image(&self, req: Request<()>) -> Result<Response<()>> {
        self.images.pull(req).await
    }

    async fn console(&self, req: Request<()>) -> Result<Response<()>> {
        Err(unserved("Console"))
    }
}
"""


def write(root: Path, *, table: str, trace: str = "container run\n", baseline=None,
          inventory: str = INVENTORY_OK, node: bool = False,
          cli_block: bool = True):
    if node:
        (root / "proto").mkdir(exist_ok=True)
        (root / "proto" / "node.proto").write_text(NODE_PROTO, encoding="utf-8")
        (root / "service.rs").write_text(NODE_SERVICE_SRC, encoding="utf-8")
    (root / "cli_baseline.tsv").write_text("=\tcontainer run\n~\tvm pause\n", encoding="utf-8")
    (root / "cli_exec_trace.tsv").write_text("# provenance\n" + trace, encoding="utf-8")
    (root / "folhas.tsv").write_text(table, encoding="utf-8")
    if "folhas:cli" not in inventory and cli_block:
        inventory += CLI_OK
    (root / "folhas-inventario.md").write_text(inventory, encoding="utf-8")
    if baseline is not None:
        (root / "folhas_baseline.json").write_text(json.dumps(baseline), encoding="utf-8")


# A table that agrees with the fixture code and the fixture trace.
GOOD = (
    "cli\tcontainer run\tA\tthe trace\n"
    "cli\tvm pause\tE\tneeds a bootable VM image\n"
    "mcp\truntime.info\tB\tno test of any kind\n"
    "mcp\tlogs.query\tC\tname-presence in tools/list only\n"
)
BASE_OK = {"surfaces": {"cli": {"proved": 1, "leaves": 2}, "mcp": {"proved": 0, "leaves": 2}}}

# The same table with the node-api fixture's two rows: one served RPC that no
# test touches (B), one that really answers `unserved` (the honest D).
NODE_GOOD = GOOD + (
    "node-api\tPullImage\tB\tno test of any kind\n"
    "node-api\tConsole\tD\tthe handler answers unserved\n"
)
INVENTORY_NODE = """\
<!-- folhas:counts:begin -->
| superficie | folhas | A | B | C | D | E | fonte |
|---|---|---|---|---|---|---|---|
| cli | **2** | 1 | 0 | 0 | 0 | 1 | x |
| mcp | **2** | 0 | 1 | 1 | 0 | 0 | x |
| node-api | **2** | 0 | 1 | 0 | 1 | 0 | x |
| **total** | **6** | **1** | **2** | **1** | **1** | **1** | — |
<!-- folhas:counts:end -->
"""


class FolhasGate(unittest.TestCase):
    def check(self, *, table, trace="container run\n", baseline=BASE_OK,
              inventory=INVENTORY_OK, node=False, cli_block=True):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            write(root, table=table, trace=trace, baseline=baseline,
                  inventory=inventory, node=node, cli_block=cli_block)
            mod = load(root, node=node)
            per_surface, failures = mod.evaluate()
            return per_surface, failures

    def test_the_published_counts_must_match_the_measured_table(self):
        """The defect this check exists for, reproduced.

        The inventario said the CLI had 7 class B and 12 class E where
        folhas.tsv measured 9 and 10. Nothing compared them, so both shipped.
        """
        drifted = INVENTORY_OK.replace(
            "| cli | **2** | 1 | 0 | 0 | 0 | 1 | x |",
            "| cli | **2** | 1 | 1 | 0 | 0 | 0 | x |",
        )
        _, failures = self.check(table=GOOD, inventory=drifted)
        self.assertTrue(
            any("inventario table says" in f and "class B" in f for f in failures),
            f"expected the drifted class count to be named, got {failures}",
        )

    def test_a_row_claiming_the_service_is_not_registered_is_named(self):
        """The defect this check exists for, reproduced.

        Twenty-nine node-api rows carried «servico inteiro declarado e nao
        registado em service.rs:router()» while the router registered all
        eleven services, `ImageService` among them. The denominator was derived
        from the protos and the class was hand-written, so the claim outlived
        the code that refuted it (measured 2026-12-18).
        """
        lying = NODE_GOOD.replace(
            "node-api\tPullImage\tB\tno test of any kind",
            "node-api\tPullImage\tB\tservico inteiro declarado e nao registado"
            " em service.rs:router()",
        )
        _, failures = self.check(table=lying, inventory=INVENTORY_NODE, node=True)
        self.assertEqual(
            [f for f in failures if "not registered" in f],
            [
                "node-api: 'PullImage' says ImageService is not registered, but "
                "service.rs:3 registers it — re-measure the row"
            ],
            f"expected the registering line to be named, got {failures}",
        )

    def test_class_d_on_a_served_rpc_is_named(self):
        """Class D is UNIMPLEMENTED or a named defect, not «nobody tested it».

        The same twenty-nine rows were class D, and class D is what the
        inventory calls its biggest open decision: a served RPC sitting there
        inflates the one number the surface is read by.
        """
        downgraded = NODE_GOOD.replace(
            "node-api\tPullImage\tB\t", "node-api\tPullImage\tD\t"
        )
        # The published counts follow the class: this test is about the class
        # check, and a counts failure on top of it would prove nothing.
        inventory = INVENTORY_NODE.replace(
            "| node-api | **2** | 0 | 1 | 0 | 1 | 0 | x |",
            "| node-api | **2** | 0 | 0 | 0 | 2 | 0 | x |",
        ).replace(
            "| **total** | **6** | **1** | **2** | **1** | **1** | **1** | — |",
            "| **total** | **6** | **1** | **1** | **1** | **2** | **1** | — |",
        )
        _, failures = self.check(table=downgraded, inventory=inventory, node=True)
        self.assertEqual(
            [f for f in failures if "class D" in f],
            [
                "node-api: 'PullImage' is class D, yet ImageService is registered "
                "(service.rs:3) and its handler does not answer `unserved` — "
                "class D is for UNIMPLEMENTED or a named defect"
            ],
            f"expected the served RPC to be named, got {failures}",
        )

    def test_the_honest_class_d_passes(self):
        """`Console` answers `unserved`, so its D is the real thing.

        Asserted on the WHOLE list and not on the node-api lines: a check that
        only ever fires is a check that cannot tell the two cases apart.
        """
        _, failures = self.check(table=NODE_GOOD, inventory=INVENTORY_NODE, node=True)
        self.assertEqual(failures, [], f"the coherent node-api table failed: {failures}")

    def test_a_drifted_leaf_total_is_named(self):
        drifted = INVENTORY_OK.replace("| mcp | **2** |", "| mcp | **9** |")
        _, failures = self.check(table=GOOD, inventory=drifted)
        self.assertTrue(
            any("says 9 leaves" in f for f in failures),
            f"expected the drifted total to be named, got {failures}",
        )

    def test_a_total_row_that_does_not_add_up_its_own_column_is_named(self):
        """The 2026-12-15 defect, reproduced in miniature.

        The real table published `712 | 355 | 216 | 60 | 65 | 16` where its own
        six surface rows — each of them checked, each of them agreeing with
        folhas.tsv — added up to `721 | 429 | 154 | 63 | 65 | 10`: five of the
        six columns adrift, `D` the only one that matched. Every other check in
        this module passed over it, because `total` is not a surface.
        """
        drifted = INVENTORY_OK.replace(
            "| **total** | **4** | **1** | **1** | **1** | **0** | **1** | — |",
            "| **total** | **4** | **1** | **5** | **1** | **0** | **1** | — |",
        )
        _, failures = self.check(table=GOOD, inventory=drifted)
        self.assertTrue(
            any("total:" in f and "says 5 for 'B'" in f and "adds up to 1" in f
                for f in failures),
            f"expected the total's own column to be added up, got {failures}",
        )

    def test_a_drifted_total_leaf_count_is_named_too(self):
        """`leaves` is the column the summary is read for, so it gets its own case."""
        drifted = INVENTORY_OK.replace("| **total** | **4** |", "| **total** | **712** |")
        _, failures = self.check(table=GOOD, inventory=drifted)
        self.assertTrue(
            any("says 712 for 'leaves'" in f and "adds up to 4" in f for f in failures),
            f"expected the drifted leaf total to be named, got {failures}",
        )

    def test_a_missing_total_row_fails_instead_of_being_unchecked(self):
        """Fail-closed: deleting the bottom line must not be how the check is dodged."""
        without = INVENTORY_OK.replace(
            "| **total** | **4** | **1** | **1** | **1** | **0** | **1** | — |\n", ""
        )
        _, failures = self.check(table=GOOD, inventory=without)
        self.assertTrue(
            any("has no `total` row" in f for f in failures),
            f"expected the absent total row to fail, got {failures}",
        )

    def test_a_total_row_that_adds_up_raises_no_complaint(self):
        """The fixture that DISTINGUISHES: a correct total must stay silent.

        Without this, a check that always fires would pass the three cases
        above and still be worthless.
        """
        _, failures = self.check(table=GOOD)
        self.assertFalse(
            [f for f in failures if f.startswith("total:") or "`total` row" in f],
            f"a correct total row must raise nothing, got {failures}",
        )

    def test_each_figure_of_the_cli_table_is_compared_with_its_source(self):
        """One row drifted at a time, and ONLY that row named: a check that
        compared the block as a whole would pass a test that drifts them all."""
        rows = {
            "all": ("| all | **2** |", "| all | **3** |"),
            "class =": ("| class `=` (keeps its spelling) | 1 |",
                        "| class `=` (keeps its spelling) | 7 |"),
            "class ~": ("| class `~` (changes spelling) | 1 |",
                        "| class `~` (changes spelling) | 7 |"),
            "class →": ("| class `→` (moves elsewhere) | 0 |",
                        "| class `→` (moves elsewhere) | 7 |"),
            "class !": ("| class `!` (removed) | 0 |", "| class `!` (removed) | 7 |"),
            "invoked under assertion": ("| invoked under assertion | **1** |",
                                        "| invoked under assertion | **2** |"),
        }
        for name, (good, bad) in rows.items():
            self.assertIn(good, CLI_OK)
            _, failures = self.check(
                table=GOOD, inventory=INVENTORY_OK + CLI_OK.replace(good, bad))
            self.assertEqual(len(failures), 1, failures)
            self.assertIn(f"for `{name}`", failures[0])
            _, failures = self.check(
                table=GOOD, inventory=INVENTORY_OK + CLI_OK.replace(good + "\n", ""))
            self.assertEqual(
                failures, [f"cli: the folhas:cli table has no `{name}` row"])

    def test_a_missing_cli_block_fails_instead_of_covering_nothing(self):
        _, failures = self.check(table=GOOD, cli_block=False)
        self.assertEqual(len(failures), 1, failures)
        self.assertIn("no folhas:cli block", failures[0])

    def test_a_numbered_section_title_may_not_carry_a_count(self):
        """The title of section 1 said 300 leaves where the table said 401."""
        titled = INVENTORY_OK + "\n## 1. CLI — 300 leaves\n"
        _, failures = self.check(table=GOOD, inventory=titled)
        self.assertEqual(len(failures), 1, failures)
        self.assertIn("'CLI — 300 leaves'", failures[0])
        # Its own ordinal is not a count, and neither is a dated note's title.
        fine = INVENTORY_OK + "\n## 1. CLI\n\n### Update of 2026-10-22\n"
        _, failures = self.check(table=GOOD, inventory=fine)
        self.assertEqual(failures, [])

    def test_a_missing_counts_block_fails_instead_of_covering_nothing(self):
        _, failures = self.check(table=GOOD, inventory="# no markers here\n")
        self.assertTrue(
            any("no folhas:counts block" in f for f in failures),
            f"expected the absent block to fail, got {failures}",
        )

    def test_a_surface_missing_from_the_counts_table_is_named(self):
        partial = INVENTORY_OK.replace("| mcp | **2** | 0 | 1 | 1 | 0 | 0 | x |\n", "")
        _, failures = self.check(table=GOOD, inventory=partial)
        self.assertTrue(
            any("absent from the counts table" in f for f in failures),
            f"expected the missing surface to be named, got {failures}",
        )

    def test_the_fixture_itself_is_clean(self):
        """Without this, every assertion below could pass for the wrong reason."""
        per_surface, failures = self.check(table=GOOD)
        self.assertEqual(failures, [])
        self.assertEqual(
            per_surface["cli"], {"proved": 1, "leaves": 2, "A": 1, "B": 0, "C": 0, "D": 0, "E": 1}
        )
        self.assertEqual(
            per_surface["mcp"], {"proved": 0, "leaves": 2, "A": 0, "B": 1, "C": 1, "D": 0, "E": 0}
        )

    def test_a_leaf_the_code_has_and_the_table_lacks_fails(self):
        """The fail-closed property: a new tool cannot land unclassified."""
        table = GOOD.replace("mcp\tlogs.query\tC\tname-presence in tools/list only\n", "")
        _, failures = self.check(table=table)
        self.assertTrue(
            any("logs.query" in f and "no row" in f for f in failures),
            f"expected the missing leaf to be named, got {failures}",
        )

    def test_a_row_for_a_leaf_the_code_lost_fails(self):
        table = GOOD + "mcp\tevents.list\tB\tADR-0025 says it exists; it does not\n"
        _, failures = self.check(table=table)
        self.assertTrue(
            any("events.list" in f and "no longer exists" in f for f in failures),
            f"expected the stale row to be named, got {failures}",
        )

    def test_a_class_a_with_no_evidence_fails(self):
        table = GOOD.replace("cli\tcontainer run\tA\tthe trace", "cli\tcontainer run\tA\t-")
        _, failures = self.check(table=table)
        self.assertTrue(
            any("container run" in f and "no evidence" in f for f in failures),
            f"expected the evidence-less claim to be named, got {failures}",
        )

    def test_a_non_a_with_no_reason_fails(self):
        """`not proved, and nobody said why` is the one state that must not be writable."""
        table = GOOD.replace("mcp\truntime.info\tB\tno test of any kind", "mcp\truntime.info\tB\t-")
        _, failures = self.check(table=table)
        self.assertTrue(
            any("runtime.info" in f and "no evidence" in f for f in failures),
            f"expected the reasonless B to be named, got {failures}",
        )

    def test_a_cli_leaf_the_trace_proves_cannot_be_demoted_by_the_table(self):
        """The trace decides the CLI's class A; the table may only agree."""
        table = GOOD.replace("cli\tcontainer run\tA\tthe trace", "cli\tcontainer run\tB\tnot run")
        _, failures = self.check(table=table)
        self.assertTrue(
            any("container run" in f and "promote it to A" in f for f in failures),
            f"expected the demotion to be refused, got {failures}",
        )

    def test_a_cli_leaf_the_trace_does_not_prove_cannot_be_promoted_by_the_table(self):
        table = GOOD.replace(
            "cli\tvm pause\tE\tneeds a bootable VM image", "cli\tvm pause\tA\twishful thinking"
        )
        _, failures = self.check(table=table)
        self.assertTrue(
            any("vm pause" in f and "does not record it executed" in f for f in failures),
            f"expected the unbacked promotion to be refused, got {failures}",
        )

    def test_a_malformed_row_fails_instead_of_being_skipped(self):
        for bad, why in [
            ("cli\tcontainer run\tA\n", "3 fields"),
            ("cli\tcontainer run\tZ\treason\n", "an unknown class"),
            ("storage\tsomething\tA\treason\n", "an unknown surface"),
        ]:
            with self.subTest(why=why):
                _, failures = self.check(table=GOOD + bad)
                self.assertTrue(failures, f"a row with {why} was silently skipped")

    def test_a_duplicate_row_fails(self):
        _, failures = self.check(table=GOOD + "mcp\truntime.info\tA\tsays otherwise twice\n")
        self.assertTrue(
            any("duplicate" in f for f in failures), f"expected a duplicate to fail, got {failures}"
        )

    def test_the_ratchet_bites_in_both_directions(self):
        """A drop is a regression; a rise without the baseline is an invisible win."""
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            # Recorded 2 proved for cli, measured 1 -> a regression.
            write(
                root,
                table=GOOD,
                baseline={
                    "surfaces": {"cli": {"proved": 2, "leaves": 2}, "mcp": {"proved": 0, "leaves": 2}}
                },
            )
            mod = load(root)
            self.assertEqual(mod.main(), 1, "a fall in proved leaves has to fail")

        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            # Recorded 0, measured 1 -> a win nobody recorded.
            write(
                root,
                table=GOOD,
                baseline={
                    "surfaces": {"cli": {"proved": 0, "leaves": 2}, "mcp": {"proved": 0, "leaves": 2}}
                },
            )
            mod = load(root)
            self.assertEqual(mod.main(), 1, "a rise without the baseline moving has to fail")

    def test_a_surface_that_changed_size_fails(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            write(
                root,
                table=GOOD,
                baseline={
                    "surfaces": {"cli": {"proved": 1, "leaves": 2}, "mcp": {"proved": 0, "leaves": 9}}
                },
            )
            mod = load(root)
            self.assertEqual(mod.main(), 1, "a surface gaining or losing a leaf has to fail")

    def test_a_missing_baseline_refuses_instead_of_passing(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            write(root, table=GOOD, baseline=None)
            mod = load(root)
            self.assertEqual(mod.main(), 1, "no baseline must never read as green")

    def test_update_refuses_to_record_over_a_failing_table(self):
        """Otherwise `--update` becomes the way to make any failure go away."""
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            write(root, table=GOOD.replace("mcp\tlogs.query\tC\tname-presence in tools/list only\n", ""))
            mod = load(root)
            mod.BASELINE.unlink(missing_ok=True)
            import sys
            argv = sys.argv
            sys.argv = ["folhas_gate.py", "--update"]
            try:
                self.assertEqual(mod.main(), 1, "--update must not paper over a broken table")
            finally:
                sys.argv = argv
            self.assertFalse(mod.BASELINE.exists(), "--update wrote a baseline anyway")


class Extractors(unittest.TestCase):
    """The real extractors, against the real tree.

    These are the numbers `docs/testing/folhas-inventario.md` publishes. If an
    extractor silently starts returning nothing — the shape it is grepping for
    changed — the gate would report a surface of zero leaves and still pass its
    own table check. These pin the magnitudes measured on 2026-10-18.
    """

    def setUp(self):
        spec = importlib.util.spec_from_file_location("fg_real", HERE / "folhas_gate.py")
        self.mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.mod)

    def test_every_surface_derives_a_plausible_denominator(self):
        for surface, fn in self.mod.SURFACES.items():
            with self.subTest(surface=surface):
                leaves = fn()
                self.assertGreater(len(leaves), 10, f"{surface} derived almost nothing")
                self.assertEqual(len(leaves), len(set(leaves)), f"{surface} derived duplicates")
                self.assertTrue(all(l.strip() for l in leaves), f"{surface} derived a blank leaf")

    def test_the_kinds_struct_definition_is_not_counted_as_a_kind(self):
        """`grep -c 'KindFacts {'` gives 26; the table has 25 rows."""
        self.assertNotIn("", self.mod.kind_plurals())
        self.assertEqual(len(self.mod.kind_plurals()) * 5, len(self.mod.kind_leaves()))

    def test_mcp_tool_names_come_from_the_attribute_not_the_function(self):
        tools = self.mod.mcp_tools()
        self.assertIn("runtime.info", tools, "the published name is dotted, not snake_case")
        self.assertNotIn("runtime_info", tools)


CI = HERE.parent / ".github" / "workflows" / "ci.yml"
MAKEFILE = HERE.parent / "Makefile"
GATE = "scripts/folhas_gate.py"


def gate_jobs(workflow: str, script: str) -> list[tuple[str, list[str]]]:
    """`(job id, the job's lines)` for every job whose body mentions `script`.

    Text, not YAML: these gates are stdlib only, and this is the same shape as
    `scripts/test_tmp_roots_gate.py:gate_steps`. A job starts at a key two
    spaces in, under the top-level `jobs:`, and ends at the next such key."""
    jobs: list[tuple[str, list[str]]] = []
    cur: list[str] | None = None
    seen_jobs = False
    for line in workflow.splitlines():
        if re.match(r"^jobs:\s*(#.*)?$", line):
            seen_jobs = True
            continue
        if not seen_jobs:
            continue
        job = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if job:
            cur = []
            jobs.append((job.group(1), cur))
        elif cur is not None:
            cur.append(line)
    return [(jid, lines) for jid, lines in jobs if any(script in l for l in lines)]


def step_running(job_lines: list[str], script: str) -> list[str] | None:
    """The lines of the job's step whose `run:` calls `script`, if any."""
    steps: list[list[str]] = []
    cur: list[str] | None = None
    for line in job_lines:
        if re.match(r"^ {6}- ", line):
            cur = [line]
            steps.append(cur)
        elif cur is not None and line.strip() and not line.startswith(" " * 7):
            cur = None
        elif cur is not None:
            cur.append(line)
    return next((s for s in steps if any(script in l for l in s)), None)


class TheCiRunsTheGate(unittest.TestCase):
    """A gate nobody runs guards nothing, and this one spent its first eleven
    commits in that state.

    `ee542004` added `folhas_gate.py` to the `gates` target of the `Makefile`,
    which reads like wiring and is not: `.github/workflows/ci.yml` does not run
    `make gates`: it runs each script as its own named step inside a job per
    concern. Measured at `e4ea083f`, `grep -rn folhas .github/` returned
    nothing, and of every `*_gate.py`/`*_ratchet.py` under `scripts/` this was
    the ONLY one no workflow reached. So a `docs/testing/folhas.tsv` drifting
    from the code denominators, or a class-`A` count going down, would have read
    green on a pull request and been caught only by whoever ran `make ci` by
    hand.

    The two parser cases are not ceremony: the thing that has to be
    distinguished is exactly a step that runs the gate from a step that runs
    `make`, because confusing them is the mistake this class exists for."""

    def test_the_parser_sees_a_step_that_runs_the_gate(self):
        wf = (
            "jobs:\n  folhas:\n    name: leaf inventory ratchet\n    steps:\n"
            "      - uses: actions/checkout@v4\n"
            f"      - name: leaves\n        run: python3 {GATE}\n"
        )
        ((jid, lines),) = gate_jobs(wf, GATE)
        self.assertEqual(jid, "folhas")
        self.assertIsNotNone(step_running(lines, GATE))

    def test_a_make_target_is_not_read_as_a_ci_step(self):
        """What `ee542004` actually did. `make gates` reaching the gate is not
        the same claim as CI reaching it, and must not satisfy this test."""
        wf = "jobs:\n  gates:\n    steps:\n      - name: gates\n        run: make gates\n"
        self.assertEqual(gate_jobs(wf, GATE), [])

    def test_ci_runs_the_gate_itself_and_not_only_the_makefile(self):
        self.assertIn(
            "folhas_gate.py",
            MAKEFILE.read_text(),
            "the `gates` target stopped running the gate locally",
        )
        jobs = gate_jobs(CI.read_text(), GATE)
        self.assertTrue(
            jobs,
            f"no job in ci.yml runs {GATE}: the gate is in the Makefile only, "
            "so a drifting table or a regressed baseline reads green on a PR",
        )
        for jid, lines in jobs:
            self.assertIsNotNone(
                step_running(lines, GATE),
                f"job `{jid}` mentions {GATE} outside a step that runs it",
            )

    def test_nothing_skips_the_gate_on_a_pull_request(self):
        """A job-level `if:` reports `skipped`, and a step-level one reports
        `success` having run nothing — `perf-probe` above is in the file for
        that exact distinction. Neither belongs on this gate: it needs no
        privilege, no toolchain and no build, so there is no condition under
        which it legitimately does not run."""
        for jid, lines in gate_jobs(CI.read_text(), GATE):
            self.assertFalse(
                [l for l in lines if re.match(r"^    if:", l)],
                f"job `{jid}` is conditional, so the gate can be skipped",
            )
            step = step_running(lines, GATE)
            self.assertFalse(
                [l for l in step if l.strip().startswith("if:")],
                f"the gate step in `{jid}` is conditional:\n" + "\n".join(step),
            )


if __name__ == "__main__":
    unittest.main(verbosity=2)
