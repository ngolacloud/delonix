#!/usr/bin/env python3
"""Tests for `scripts/po_coverage_ratchet.py`.

Run by the CI job `script tests`, which invokes every `scripts/test_*.py`.

The decisive case is `a_reworded_message_fails_even_though_its_old_msgid_stays`:
it is the 2026-12-06 defect in miniature. The English of a message changed, its
old entry stayed in `pt.po`, and the binary printed English under `--l18n=pt`
with nothing anywhere going red.

The lexer cases exist because a regex over raw text gets each of them wrong and
still prints a confident number: a call written in a doc comment, a literal
split with `\\`-newline, a `'"'` char literal that would open a phantom string.
"""

from __future__ import annotations

import importlib.util
import io
import json
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(root: Path):
    """Load the gate with every path it reads pointed into a temp tree."""
    spec = importlib.util.spec_from_file_location("pcr", HERE / "po_coverage_ratchet.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    mod.ROOT = root
    mod.SRC = root / "src"
    mod.PO = root / "pt.po"
    mod.BASELINE = root / "po_coverage_baseline.json"
    return mod


def entry(msgid: str, msgstr: str) -> str:
    esc = lambda s: s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return f'msgid "{esc(msgid)}"\nmsgstr "{esc(msgstr)}"\n\n'


class Tree:
    def __init__(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "src").mkdir()
        self.po("")
        self.g = load(self.root)

    def rs(self, name: str, body: str) -> None:
        (self.root / "src" / name).write_text(body, encoding="utf-8")

    def po(self, body: str) -> None:
        (self.root / "pt.po").write_text('msgid ""\nmsgstr "header"\n\n' + body, encoding="utf-8")

    def baseline(self, entries: list[str], dynamic: list[str] | None = None) -> None:
        (self.root / "po_coverage_baseline.json").write_text(
            json.dumps({"schema": 2, "missing": entries, "dynamic": dynamic or []}),
            encoding="utf-8",
        )

    def run(self, *argv: str) -> tuple[int, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = self.g.main(list(argv))
        return rc, out.getvalue() + err.getvalue()

    def close(self) -> None:
        self.tmp.cleanup()


class Gate(unittest.TestCase):
    def setUp(self) -> None:
        self.t = Tree()

    def tearDown(self) -> None:
        self.t.close()

    def test_a_translated_message_passes(self):
        self.t.rs("a.rs", 'fn f() { super::po::t("hello"); }\n')
        self.t.po(entry("hello", "olá"))
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_reworded_message_fails_even_though_its_old_msgid_stays(self):
        self.t.rs("a.rs", 'fn f() { po::t("`baseline:` needs a known base"); }\n')
        self.t.po(entry("`baseline:` needs an apt base", "precisa de uma base apt"))
        rc, out = self.t.run()
        self.assertEqual(rc, 1)
        line = next(l for l in out.splitlines() if "needs a known base" in l)
        self.assertTrue(line.startswith("po-coverage: src/a.rs:1: no pt.po translation"), line)

    def test_an_empty_msgstr_counts_as_missing(self):
        # `po::t` falls back to the English on an empty msgstr, so must the gate.
        self.t.rs("a.rs", 'fn f() { po::t("hello"); }\n')
        self.t.po(entry("hello", ""))
        rc, _ = self.t.run()
        self.assertEqual(rc, 1)

    def test_a_baselined_message_passes_and_a_stale_entry_fails(self):
        self.t.rs("a.rs", 'fn f() { po::t("one"); po::tf("two {n}", &[("n", "2")]); }\n')
        self.t.baseline(["one", "two {n}"])
        self.assertEqual(self.t.run()[0], 0)
        self.t.po(entry("one", "um"))
        rc, out = self.t.run()
        self.assertEqual(rc, 1)
        self.assertIn("still lists 'one', which is no longer missing", out)

    def test_update_only_shrinks(self):
        self.t.rs("a.rs", 'fn f() { po::t("one"); po::t("brand new"); }\n')
        self.t.baseline(["gone", "one"])
        rc, out = self.t.run("--update")
        self.assertEqual(rc, 1, "a new missing message must not be accepted by --update")
        self.assertIn("NOT added (1)", out)
        data = json.loads((self.t.root / "po_coverage_baseline.json").read_text())
        self.assertEqual(data["missing"], ["one"])

    def test_an_unsorted_or_duplicated_baseline_fails(self):
        self.t.rs("a.rs", 'fn f() { po::t("a"); po::t("b"); }\n')
        self.t.baseline(["b", "a"])
        self.assertIn("not sorted", self.t.run()[1])
        self.t.baseline(["a", "a", "b"])
        self.assertIn("more than once", self.t.run()[1])


class Placeholders(unittest.TestCase):
    """No baseline: each of these fails on its own, and the clean case passes."""

    def setUp(self) -> None:
        self.t = Tree()
        self.t.po(entry("port {port} is taken by '{owner}'", "a porta {port} está ocupada por '{owner}'"))

    def tearDown(self) -> None:
        self.t.close()

    def fails_with(self, rs: str, needle: str) -> str:
        self.t.rs("a.rs", rs)
        rc, out = self.t.run()
        self.assertEqual(rc, 1, out)
        line = next((l for l in out.splitlines() if needle in l), None)
        self.assertIsNotNone(line, out)
        return line

    def test_matching_keys_pass_in_any_order_and_layout(self):
        self.t.rs("a.rs", 'fn f() { po::tf(\n "port {port} is taken by \'{owner}\'",\n'
                  ' &[\n ("owner", &o.to_string()),\n ("port", &join(", ", p)),\n ],\n ); }\n')
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_placeholder_with_no_key_fails(self):
        line = self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", &[("port", p)]); }\n',
                               "has no key for {owner}")
        self.assertTrue(line.startswith("po-coverage: src/a.rs:1: "), line)

    def test_a_key_with_no_placeholder_fails(self):
        self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", '
                        '&[("port", p), ("owner", o), ("pid", d)]); }\n', "passes {pid}, which the msgid never shows")

    def test_a_key_given_twice_fails(self):
        self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", '
                        '&[("port", p), ("owner", o), ("port", q)]); }\n', "passes {port} more than once")

    def test_a_non_literal_slice_fails(self):
        self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", &subs); }\n',
                        "is not an inline")
        self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", &[("port", p)][..]); }\n',
                        "is not an inline")

    def test_branches_of_a_nested_tf_share_the_keys(self):
        # One branch may leave out a key the other shows; every key must be shown
        # by SOME branch, and every placeholder of EVERY branch needs a key.
        self.t.po(entry("x {n}", "x {n}") + entry("y", "y") + entry("y {m}", "y {m}"))
        self.t.rs("a.rs", 'fn f() { po::tf(if a { "x {n}" } else { "y" }, &[("n", v)]); }\n')
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)
        line = self.fails_with('fn f() { po::tf(if a { "x {n}" } else {\n "y {m}" }, &[("n", v)]); }\n',
                               "has no key for {m}")
        self.assertTrue(line.startswith("po-coverage: src/a.rs:2: po::tf('y {m}')"), line)

    def test_a_dynamic_tf_is_left_to_the_flagger(self):
        # No literal, no msgid to compare: the placeholder checks say nothing; the
        # dynamic list (named here) is what governs it.
        self.t.rs("a.rs", "fn f() { po::tf(template, &subs); }\n")
        self.t.baseline([], dynamic=["src/a.rs  tf(template)"])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_nested_po_t_literal_with_a_placeholder_fails(self):
        self.t.po(entry("a {n}", "a {n}") + entry("b", "b"))
        self.fails_with('fn f() { po::t(if c { "b" } else { "a {n}" }); }\n', "po::t('a {n}') carries {n}")

    def test_po_t_with_a_placeholder_fails(self):
        self.t.po(entry("{n} left", "faltam {n}"))
        self.fails_with('fn f() { po::t("{n} left"); }\n', "`t` substitutes nothing")

    def test_a_translation_that_drops_or_invents_a_placeholder_fails(self):
        self.t.po(entry("port {port} is taken by '{owner}'", "a porta {porta} está ocupada"))
        line = self.fails_with('fn f() { po::tf("port {port} is taken by \'{owner}\'", '
                               '&[("port", p), ("owner", o)]); }\n', "the translation of")
        self.assertIn("drops {owner}, {port} and invents {porta}", line)


class Lexer(unittest.TestCase):
    def sites(self, src: str) -> list[str]:
        t = Tree()
        try:
            t.rs("a.rs", src)
            return [m for m, _ in t.g.call_sites(t.root / "src" / "a.rs", src)]
        finally:
            t.close()

    def test_a_call_in_a_comment_is_not_a_call_site(self):
        src = '/// tf("port {port} is taken", &[])\n// po::t("x")\n/* po::t("y") /* nested */ */\n'
        self.assertEqual(self.sites(src), [])

    def test_continuation_and_escapes_decode_as_rust_does(self):
        src = 'fn f() { po::t(\n    "line one\\n\\\n     \\x20 two \\"q\\" \\u{e9}"); }\n'
        self.assertEqual(self.sites(src), ['line one\n  two "q" é'])

    def test_raw_strings_and_char_literals(self):
        src = (
            "fn f<'a>(x: &'a str) { let c = '\"'; let d = '\\''; "
            'po::t(r#"raw "quoted""#); po::t("after"); }\n'
        )
        self.assertEqual(self.sites(src), ['raw "quoted"', "after"])

    def test_bare_calls_count_only_when_imported_from_po(self):
        src = 'use super::po::{t, tf};\nfn f() { t("a"); tf("b {n}", &[]); x.t("no"); fn t() {} }\n'
        self.assertEqual(self.sites(src), ["a", "b {n}"])
        self.assertEqual(self.sites('fn f() { t("not ours"); other::t("nor this"); }\n'), [])

    def test_a_non_literal_argument_is_skipped(self):
        self.assertEqual(self.sites("fn f() { po::t(MSG); po::t(&s); }\n"), [])


class PoParser(unittest.TestCase):
    def test_mirrors_po_rs_parse_po(self):
        g = load(Path("/nonexistent"))
        src = (
            'msgid ""\nmsgstr "meta"\n\n# c\nmsgid ""\n"line one \\"quoted\\"\\n"\n"line two"\n'
            'msgstr ""\n"linha um\\n"\n"linha dois"\n'
        )
        self.assertEqual(g.parse_po(src), {'line one "quoted"\nline two': "linha um\nlinha dois"})

    def test_a_msgid_ending_in_an_escaped_quote_keeps_it(self):
        # The 2026-12-06 po.rs defect: `unquote` trimmed EVERY trailing `"`, so this
        # key lost its closing quote and the translation never matched.
        g = load(Path("/nonexistent"))
        cat = g.parse_po('msgid "git commit -m \\"x\\""\nmsgstr "ok"\n')
        self.assertEqual(cat, {'git commit -m "x"': "ok"})


class NestedLiterals(unittest.TestCase):
    """A literal that is not the token right after the paren is still a msgid."""

    def setUp(self) -> None:
        self.t = Tree()

    def tearDown(self) -> None:
        self.t.close()

    def test_both_arms_of_an_if_are_messages(self):
        # The 2026-12-07 hole: the argument starts with `if`, so a gate that read
        # one token saw NEITHER branch. Three real messages hid here.
        self.t.rs("a.rs", 'fn f(){ super::po::t(if rm { "closed" } else { "open" }); }')
        self.t.po(entry("closed", "fechada"))
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 1, out)
        self.assertIn("'open'", out)
        # And the translated arm is NOT reported: the check is per message.
        self.assertNotIn("'closed'", out)

    def test_every_arm_of_a_match_is_a_message(self):
        self.t.rs(
            "a.rs",
            'fn f(){ super::po::t(match x { A => "one", B => "two", C => "three" }); }',
        )
        self.t.po(entry("one", "um"))
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 1, out)
        for falta in ("'two'", "'three'"):
            self.assertIn(falta, out)

    def test_a_placeholder_name_is_not_a_message(self):
        # The boundary that makes the above safe. Without it, `tf`'s substitution
        # list would demand a translation for "sock" and ", " — and a gate that
        # asks for those gets turned off by whoever has to answer it.
        # `{x}` is in the msgid so the two keys are both used: the placeholder
        # checks would otherwise (rightly) flag `x` as a value the user never sees.
        self.t.rs("a.rs", 'fn f(){ super::po::tf("hi {sock} {x}", &[("sock", &s), ("x", &y)]); }')
        self.t.po(entry("hi {sock} {x}", "olá {sock} {x}"))
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)
        self.assertNotIn("sock", out.replace("hi {sock}", ""))


class Flagger(unittest.TestCase):
    """`po::t` with a key the source does not spell: allowed, but never silently."""

    def setUp(self) -> None:
        self.t = Tree()

    def tearDown(self) -> None:
        self.t.close()

    def test_a_dynamic_lookup_outside_the_baseline_fails(self):
        self.t.rs("a.rs", "fn f(){ super::po::t(what); }")
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 1, out)
        self.assertIn("a key no reader of the source can see", out)
        self.assertIn("t(what)", out)

    def test_naming_it_in_the_baseline_passes(self):
        self.t.rs("a.rs", "fn f(){ super::po::t(what); }")
        self.t.baseline([], ["src/a.rs  t(what)"])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_literal_is_not_flagged_as_dynamic(self):
        # The control. If this failed, the flagger would be firing on everything
        # and the 28 entries would mean nothing.
        self.t.rs("a.rs", 'fn f(){ super::po::t("hi"); }')
        self.t.po(entry("hi", "olá"))
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_baselined_site_that_became_a_literal_fails_until_dropped(self):
        # The other direction, same as the message list: debt that was paid has to
        # leave the baseline in the commit that paid it, or the file rots into a
        # list nobody trusts.
        self.t.rs("a.rs", 'fn f(){ super::po::t("hi"); }')
        self.t.po(entry("hi", "olá"))
        self.t.baseline([], ["src/a.rs  t(what)"])
        rc, out = self.t.run()
        self.assertEqual(rc, 1, out)
        self.assertIn("no longer there", out)
        rc, out = self.t.run("--update")
        self.assertEqual(rc, 0, out)
        self.assertEqual(self.t.g.load_dynamic(), [])

    def test_update_never_adds_a_dynamic_site(self):
        self.t.rs("a.rs", "fn f(){ super::po::t(what); }")
        self.t.baseline([])
        rc, out = self.t.run("--update")
        self.assertEqual(rc, 1, out)
        self.assertIn("NOT added", out)
        self.assertEqual(self.t.g.load_dynamic(), [])

    def test_the_key_carries_no_line_number(self):
        # Keyed by expression, not position: a branch that inserts a line above
        # must not conflict on this file.
        self.t.rs("a.rs", "fn f(){ super::po::t(what); }")
        self.t.baseline([], ["src/a.rs  t(what)"])
        self.assertEqual(self.t.run()[0], 0)
        self.t.rs("a.rs", "// uma linha nova\n// e outra\nfn f(){ super::po::t(what); }")
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_repeats_in_one_file_are_one_decision(self):
        # `codes.rs` calls `t(c.message)` three times for the same reason. Three
        # baseline lines would be three places to edit for one choice.
        self.t.rs("a.rs", "fn f(){ super::po::t(c . message); super::po::t(c . message); }")
        self.t.baseline([], ["src/a.rs  t(c . message)"])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)

    def test_a_definition_is_not_a_call(self):
        # `pub fn t(en: &'static str)` in po.rs must not flag itself.
        self.t.rs("po.rs", 'pub fn t(en: &\'static str) -> &\'static str { en }')
        self.t.baseline([])
        rc, out = self.t.run()
        self.assertEqual(rc, 0, out)


if __name__ == "__main__":
    unittest.main()
