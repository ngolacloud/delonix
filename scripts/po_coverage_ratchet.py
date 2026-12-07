#!/usr/bin/env python3
"""Every message the CLI hands to `po::t` / `po::tf` has a `pt.po` translation —
or is named, one by one, in `scripts/po_coverage_baseline.json`.

THE DEFECT THIS EXISTS FOR. `po::t(en)` looks `en` up in the embedded catalog at
RUN time and, finding nothing, prints `en` itself: "the UI never goes mute over a
missing msgid" (`bins/delonix/src/cmd/po.rs`). That fallback is right for the
user and blind for the developer. A message whose English changes keeps its old
msgid in `pt.po`, the new text has no entry, and `--l18n=pt` silently prints
English — no test, no gate, no warning. Measured 2026-12-06: the two `baseline:`
messages of `vmspec.rs` had been reworded for dnf bases, their catalog entries
still carried the apt-only wording, and nothing anywhere could see it. The only
tests on the catalog (`po.rs`) check the `Error` wrappers, not the call sites.

So this gate reads the call sites. It takes every STRING LITERAL in the first
argument of `po::t(` / `po::tf(` (and of a bare `t(` / `tf(` in a file that
imports them from `po`), decodes it as Rust does, and looks it up in `pt.po`
parsed the way `po.rs::parse_po` parses it. A message with no entry, or with an
empty `msgstr` (which `po::t` also treats as missing), is MISSING.

EVERY literal in that argument, and not only the token after the paren:
`t(if rm { "route closed: {from}" } else { "route open: {from}" })` hands the
catalog one of two keys. Reading one token saw NEITHER, because the argument
starts with `if`. Eight such sites were invisible until 2026-12-07, and they hid
three untranslated messages (`stack.rs`'s "sunset", `storage_pool.rs`'s "no
(declared by the administrator…)" and `vmfile.rs`'s "extracting the kernel and
initrd"). The boundary is the first argument's top-level comma, deliberately:
`tf("…", &[("sock", &x)])` must not demand a translation for `"sock"`, which is
a placeholder NAME and not a message.

AND THE FLAGGER. When that argument holds no literal at all — `po::t(what)`,
`tf(template, …)`, `t(c.message)` — no reader of the source can say which key
the catalog is asked for, so this gate cannot check it and neither can the next
person. That is not a defect: it is how a table-driven message works. It is a
place where the English fallback can reach a `pt` operator with nothing able to
notice, so it needs a test of its own that walks the same source the message
comes from. Those sites are therefore an allowlist too, in `dynamic`, with the
same two-way discipline: a new one fails until it is named by hand, and a named
one that stopped being dynamic fails until `--update` drops it. Measured
2026-12-07: 38 call sites, 28 distinct entries — the key collapses repeats, so
`codes.rs`'s three `t(c.message)` are one decision and not three. Each is keyed
by `<path>  <expression>`, never by line —
a line number churns on edits above it and would conflict between branches that
changed nothing here.

PLACEHOLDERS, checked with no baseline (all were zero when this was added,
2026-12-07, so any hit is new). `tf` substitutes `{name}` by plain text
replacement after the lookup, so each of these prints wrong with no error:
  * a `tf` whose keys do not match the `{placeholders}` of its literal(s): a
    placeholder with no key prints as `{name}`; a key no literal shows is a value
    the user never sees; a key given twice substitutes only the first value.
    With several literals (`tf(if a { "x {n}" } else { "y" }, …)`) every
    placeholder of every branch needs a key, and every key must appear in at
    least one branch;
  * a `tf` with a literal first argument whose second argument is not an inline
    `&[("key", value), ...]` slice: its keys cannot be read, so the check above
    cannot be made. (A `tf` with NO literal is a dynamic lookup, below: there is
    no msgid to compare with);
  * a `po::t` literal containing a `{placeholder}`: `t` substitutes nothing, so
    the braces reach the user. It should be `tf`;
  * a `pt.po` msgstr that does not carry the same `{placeholders}` as its msgid
    — the translation drops a value, or prints a `{name}` nobody fills.

It is an ALLOWLIST, not a count, and it moves one way:
  * a missing message that is not in the baseline fails: translate it in
    `bins/delonix/data/pt.po`. If it deliberately has no translation (it is a
    format with no words, say), add it to the baseline BY HAND — the diff of the
    baseline is then where a reviewer sees the decision;
  * a baseline entry that is no longer missing (translated, reworded or deleted)
    fails until it is removed from the baseline in the same commit:
    `--update` does that, and ONLY that. It never adds an entry.
A count would conflict on every pair of branches that each translate one string
and could not say WHICH string is new; a sorted list of msgids merges cleanly
unless two branches touch neighbouring messages.

What it does NOT see, on purpose: strings that reach the catalog through
`po::t_dyn` (engine-crate errors rendered at output) or `translate_help` (clap
help), whose text is built at run time. So a `pt.po` entry that no literal uses
is not reported as orphaned — it may be serving one of those paths.

  python3 scripts/po_coverage_ratchet.py            # the gate
  python3 scripts/po_coverage_ratchet.py --list     # every missing message and dynamic site
  python3 scripts/po_coverage_ratchet.py --update   # drop entries that no longer apply

stdlib only, like the other Python gates.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "bins" / "delonix" / "src"
PO = ROOT / "bins" / "delonix" / "data" / "pt.po"
BASELINE = Path(__file__).resolve().parent / "po_coverage_baseline.json"

SCHEMA = 2

# The functions whose first argument is a catalog key. `t_dyn` and `t_help` are
# left out: their argument is built at run time, there is no literal to read.
LOOKUP_FNS = ("t", "tf")

# A file that imports `t`/`tf` from the po module may call them bare.
_PO_IMPORT = re.compile(r"\buse\s+[\w:]*\bpo::(?:\{([^}]*)\}|(\w+))\s*;")


# ---------------------------------------------------------------------------
# pt.po, parsed exactly as `po.rs::parse_po` parses it. If the two disagree the
# gate reports the catalog the gate imagines, not the one the binary embeds, so
# keep this a line-for-line mirror and change both together.
# ---------------------------------------------------------------------------
def po_unquote(s: str) -> str:
    inner = s.strip()
    if inner.startswith('"'):
        inner = inner[1:]
    if inner.endswith('"'):
        inner = inner[:-1]
    out = []
    i = 0
    while i < len(inner):
        c = inner[i]
        if c == "\\":
            i += 1
            if i == len(inner):
                out.append("\\")
                break
            nxt = inner[i]
            out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\"}.get(nxt, "\\" + nxt))
        else:
            out.append(c)
        i += 1
    return "".join(out)


def parse_po(src: str) -> dict[str, str]:
    cat: dict[str, str] = {}
    msgid, msgstr = [], []
    state = 0  # 0 outside, 1 in msgid, 2 in msgstr

    def flush() -> None:
        key = "".join(msgid)
        if key:
            cat[key] = "".join(msgstr)
        msgid.clear()
        msgstr.clear()

    for raw in src.splitlines():
        line = raw.strip()
        if line.startswith("msgid "):
            if state == 2:
                flush()
            state = 1
            msgid.append(po_unquote(line[len("msgid "):]))
        elif line.startswith("msgstr "):
            state = 2
            msgstr.append(po_unquote(line[len("msgstr "):]))
        elif line.startswith('"'):
            if state == 1:
                msgid.append(po_unquote(line))
            elif state == 2:
                msgstr.append(po_unquote(line))
        elif (not line or line.startswith("#")) and state == 2:
            flush()
            state = 0
    if state == 2:
        flush()
    return cat


# ---------------------------------------------------------------------------
# Rust source: just enough of a lexer to skip comments, tell a char literal from
# a lifetime, and decode string literals. A regex over raw text would read the
# `tf("port {port} ...")` in a doc comment as a call site.
# ---------------------------------------------------------------------------
_SIMPLE_ESC = {"n": "\n", "r": "\r", "t": "\t", "\\": "\\", "0": "\0", "'": "'", '"': '"'}


def _rust_unescape(body: str) -> str:
    out = []
    i = 0
    while i < len(body):
        c = body[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        nxt = body[i + 1]
        if nxt == "\n":
            # A line continuation eats the newline and the next line's leading
            # whitespace.
            i += 2
            while i < len(body) and body[i] in " \t\n\r":
                i += 1
        elif nxt == "x":
            out.append(chr(int(body[i + 2 : i + 4], 16)))
            i += 4
        elif nxt == "u":
            end = body.index("}", i)
            out.append(chr(int(body[i + 3 : end].replace("_", ""), 16)))
            i = end + 1
        else:
            out.append(_SIMPLE_ESC[nxt])
            i += 2
    return "".join(out)


def tokens(src: str):
    """Yield (kind, value, line) with kind in {ident, str, punct}; comments,
    char literals and numbers are skipped."""
    i, n, line = 0, len(src), 1
    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace():
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
        elif src.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    line += src[i] == "\n"
                    i += 1
        elif c == '"' or (c in "rb" and re.match(r'(?:b?r#*"|b")', src[i:])):
            m = re.match(r'(b?)(r?)(#*)"', src[i:])
            raw, hashes = m.group(2), m.group(3)
            start_line, j = line, i + m.end()
            if raw:
                close = '"' + hashes
                k = src.index(close, j)
                body = src[j:k]
                i = k + len(close)
            else:
                k = j
                while src[k] != '"':
                    k += 2 if src[k] == "\\" else 1
                body = _rust_unescape(src[j:k])
                i = k + 1
            line += src[j:i].count("\n")
            if not m.group(1):
                yield ("str", body, start_line)
        elif c == "'":
            # A char literal ('a', '\n', '\u{1F600}', '"') or a lifetime ('a).
            m = re.match(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^\\'])'", src[i:])
            i += m.end() if m else 1
        elif c.isalpha() or c == "_":
            m = re.match(r"[A-Za-z_][A-Za-z0-9_]*", src[i:])
            yield ("ident", m.group(0), line)
            i += m.end()
        elif c.isdigit():
            m = re.match(r"[0-9][0-9A-Za-z_.]*", src[i:])
            i += m.end()
        elif src.startswith("::", i):
            yield ("punct", "::", line)
            i += 2
        else:
            yield ("punct", c, line)
            i += 1


def bare_imports(src: str) -> set[str]:
    """The lookup functions a file imports from the po module."""
    found: set[str] = set()
    for group, single in _PO_IMPORT.findall(src):
        names = [x.strip() for x in group.split(",")] if group else [single]
        found.update(x for x in names if x in LOOKUP_FNS)
    return found


def first_arg(toks: list, k: int) -> list:
    """The tokens of the FIRST argument of the call whose name is at `toks[k]`.

    Bounded by the top-level comma, so `tf("…", &[("sock", &x)])` yields only the
    format string: the `"sock"` of the substitution list is a PLACEHOLDER NAME,
    not a message, and demanding a translation for it would be nonsense. That
    boundary is the whole reason this is a function and not an index.
    """
    depth, j, out = 0, k + 2, []
    while j < len(toks):
        kind, val, _ = toks[j]
        if val in "([{":
            depth += 1
        elif val in ")]}":
            if depth == 0:
                break
            depth -= 1
        elif val == "," and depth == 0:
            break
        out.append(toks[j])
        j += 1
    return out


def _is_lookup(toks: list, k: int, bare: set[str]) -> bool:
    """Whether `toks[k]` names a catalog lookup being CALLED."""
    kind, val, _ = toks[k]
    if kind != "ident" or val not in LOOKUP_FNS:
        return False
    if k + 2 >= len(toks) or toks[k + 1][1] != "(":
        return False
    prev = toks[k - 1][1] if k else ""
    if prev == "::" and k >= 2 and toks[k - 2][1] == "po":
        return True
    return val in bare and prev not in ("::", ".", "fn")


def call_sites(path: Path, src: str) -> list[tuple[str, str]]:
    """(msgid, "file:line") for every string literal in a lookup's first argument.

    Every literal, not just one: `t(if rm { "route closed" } else { "route open" })`
    hands the catalog TWO keys depending on the branch taken, and reading only the
    token right after the paren saw neither — the argument starts with `if`. Eight
    such call sites were invisible until 2026-12-07, hiding three untranslated
    messages.
    """
    rel = path.relative_to(ROOT).as_posix()
    bare = bare_imports(src)
    toks = list(tokens(src))
    out = []
    for k in range(len(toks)):
        if not _is_lookup(toks, k, bare):
            continue
        for kind, val, line in first_arg(toks, k):
            if kind == "str":
                out.append((val, f"{rel}:{line}"))
    return out


def dynamic_sites(path: Path, src: str) -> list[tuple[str, str]]:
    """(entry, "file:line") for every lookup whose first argument holds NO literal.

    The message then comes from a variable, a field or a call — `po::t(what)`,
    `tf(template, …)` — and no reader of the source can say which catalog key it
    will be. Such a site is NOT a defect: it is how a table-driven message works.
    It is a place where `po::t`'s English fallback can print English to a `pt`
    operator with no gate able to notice, so each one has to be covered by a test
    of its own, and that is a decision, not an accident. Hence the allowlist.

    The entry is "<path>  <expression>" — the expression and NOT the line, because
    a line number churns on every edit above it and would make the baseline
    conflict between branches that changed nothing about these calls.
    """
    rel = path.relative_to(ROOT).as_posix()
    bare = bare_imports(src)
    toks = list(tokens(src))
    out = []
    for k in range(len(toks)):
        if not _is_lookup(toks, k, bare):
            continue
        arg = first_arg(toks, k)
        if any(kind == "str" for kind, _, _ in arg):
            continue
        expr = " ".join(val for _, val, _ in arg)
        out.append((f"{rel}  {toks[k][1]}({expr})", f"{rel}:{toks[k][2]}"))
    return out


_PLACEHOLDER = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")


def placeholders(s: str) -> set[str]:
    """The `{name}` placeholders `tf` would substitute in `s`."""
    return set(_PLACEHOLDER.findall(s))


def _fmt(names) -> str:
    return ", ".join("{" + n + "}" for n in sorted(names))


def subs_keys(toks: list, j: int) -> list[str] | None:
    """The keys, in order, of the `&[("key", value), ...]` slice that starts at the
    top-level comma `toks[j]` (the one that ends a `tf`'s first argument); None
    when the second argument is not such an inline slice — a variable, a call, or
    a slice that is then indexed — so its keys cannot be read. Only the FIRST
    element of each tuple is a key: the `", "` of a `.join(", ")` inside a value
    sits deeper, or after a comma, and is not one."""
    if j + 2 >= len(toks) or toks[j][1] != "," or toks[j + 1][1] != "&" or toks[j + 2][1] != "[":
        return None
    stack, keys = ["(", "["], []
    j += 3
    while j < len(toks) and stack:
        kind, val, _ = toks[j]
        if kind == "punct" and val in "([{":
            stack.append(val)
        elif kind == "punct" and val in ")]}":
            stack.pop()
            if stack == ["("]:
                # The slice closed: only `)` or `,` `)` may follow it.
                rest = [t[1] for t in toks[j + 1 : j + 3]]
                return keys if rest[:1] == [")"] or rest == [",", ")"] else None
        elif kind == "str" and stack == ["(", "[", "("] and toks[j - 1][1] == "(":
            keys.append(val)
        j += 1
    return None


def placeholder_sites(path: Path, src: str):
    """Yield (fn, [(literal, "file:line")], keys) for every lookup whose first
    argument holds at least one literal; keys is `subs_keys` for `tf`, None for `t`.
    Dynamic lookups are left to the flagger: they have no msgid to compare."""
    rel = path.relative_to(ROOT).as_posix()
    bare = bare_imports(src)
    toks = list(tokens(src))
    for k in range(len(toks)):
        if not _is_lookup(toks, k, bare):
            continue
        arg = first_arg(toks, k)
        lits = [(val, f"{rel}:{line}") for kind, val, line in arg if kind == "str"]
        if not lits:
            continue
        fn = toks[k][1]
        keys = subs_keys(toks, k + 2 + len(arg)) if fn == "tf" else None
        yield fn, lits, keys


def placeholder_problems() -> list[str]:
    """The placeholder checks of the module docstring; no baseline."""
    out = []
    for path in sorted(SRC.rglob("*.rs")):
        src = path.read_text(encoding="utf-8")
        for fn, lits, keys in placeholder_sites(path, src):
            where, first = lits[0][1], lits[0][0]
            if fn == "t":
                for lit, at in lits:
                    if placeholders(lit):
                        out.append(
                            f"{at}: po::t({lit!r}) carries {_fmt(placeholders(lit))} but `t` "
                            f"substitutes nothing, so the braces reach the user — use po::tf "
                            f"with those keys"
                        )
                continue
            if keys is None:
                out.append(
                    f"{where}: po::tf({first!r}, …) — the second argument is not an inline "
                    f"`&[(\"key\", value), ...]` slice, so this gate cannot check its keys "
                    f"against the msgid's placeholders; write the slice inline"
                )
                continue
            shown: set[str] = set()
            for lit, at in lits:
                shown |= placeholders(lit)
                unfilled = placeholders(lit) - set(keys)
                if unfilled:
                    out.append(f"{at}: po::tf({lit!r}) has no key for {_fmt(unfilled)} — it prints literally")
            unused = set(keys) - shown
            if unused:
                out.append(f"{where}: po::tf({first!r}) passes {_fmt(unused)}, which the msgid never shows")
            dup = sorted({x for x in keys if keys.count(x) > 1})
            if dup:
                out.append(f"{where}: po::tf({first!r}) passes {_fmt(dup)} more than once — only the first is used")
    cat = parse_po(PO.read_text(encoding="utf-8"))
    for msgid, msgstr in sorted(cat.items()):
        if not msgstr:
            continue
        have, want = placeholders(msgstr), placeholders(msgid)
        if have != want:
            lost, extra = want - have, have - want
            parts = ([f"drops {_fmt(lost)}"] if lost else []) + ([f"invents {_fmt(extra)}"] if extra else [])
            out.append(f"{PO.name}: the translation of {msgid!r} {' and '.join(parts)}")
    return out


def missing() -> dict[str, list[str]]:
    """msgid -> the places that print it, for every message pt.po cannot translate."""
    cat = parse_po(PO.read_text(encoding="utf-8"))
    out: dict[str, list[str]] = {}
    for path in sorted(SRC.rglob("*.rs")):
        src = path.read_text(encoding="utf-8")
        for msgid, where in call_sites(path, src):
            if not cat.get(msgid):
                out.setdefault(msgid, []).append(where)
    return out


def dynamic() -> dict[str, list[str]]:
    """entry -> the places it appears, for every lookup with no literal to read."""
    out: dict[str, list[str]] = {}
    for path in sorted(SRC.rglob("*.rs")):
        src = path.read_text(encoding="utf-8")
        for entry, where in dynamic_sites(path, src):
            out.setdefault(entry, []).append(where)
    return out


def load_baseline() -> list[str]:
    if not BASELINE.exists():
        return []
    data = json.loads(BASELINE.read_text(encoding="utf-8"))
    if data.get("schema") != SCHEMA:
        raise SystemExit(f"{BASELINE.name}: schema {data.get('schema')!r}, expected {SCHEMA}")
    return list(data.get("missing", []))


def load_dynamic() -> list[str]:
    """The sanctioned list of lookups whose key is not readable in the source."""
    if not BASELINE.exists():
        return []
    data = json.loads(BASELINE.read_text(encoding="utf-8"))
    if data.get("schema") != SCHEMA:
        raise SystemExit(f"{BASELINE.name}: schema {data.get('schema')!r}, expected {SCHEMA}")
    return list(data.get("dynamic", []))


def write_baseline(entries: list[str], dyn: list[str] | None = None) -> None:
    data = {
        "schema": SCHEMA,
        "missing": sorted(set(entries)),
        "dynamic": sorted(set(dyn if dyn is not None else load_dynamic())),
    }
    BASELINE.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def dynamic_problems(dyn: dict[str, list[str]], base: list[str]) -> list[str]:
    """The flagger, with the same two-way discipline the message list has."""
    out = []
    if base != sorted(base):
        out.append(f"{BASELINE.name}: the 'dynamic' list is not sorted — run --update")
    known = set(base)
    for entry in sorted(set(dyn) - known):
        out.append(
            f"{dyn[entry][0]}: this hands `po::t`/`po::tf` a key no reader of the source "
            f"can see — {entry.split('  ', 1)[1]}. Pass a literal if you can. If it has to "
            f"stay dynamic, cover it with a test that walks the SAME source the message "
            f"comes from (a table, an exhaustive match), then add this line by hand to the "
            f"'dynamic' list of scripts/{BASELINE.name}:\n    {entry}"
        )
    for entry in sorted(known - set(dyn)):
        out.append(
            f"{BASELINE.name} still lists the dynamic lookup {entry!r}, which is no longer "
            f"there (it now passes a literal, moved, or was deleted) — run "
            f"`python3 scripts/po_coverage_ratchet.py --update` in this commit"
        )
    return out


def problems(miss: dict[str, list[str]], base: list[str]) -> list[str]:
    out = []
    dupes = sorted({m for m in base if base.count(m) > 1})
    for m in dupes:
        out.append(f"{BASELINE.name} lists this message more than once: {m!r}")
    if base != sorted(base):
        out.append(f"{BASELINE.name} is not sorted — run --update to rewrite it")
    known = set(base)
    for msgid in sorted(set(miss) - known):
        out.append(
            f"{miss[msgid][0]}: no pt.po translation for {msgid!r} — add a msgid/msgstr "
            f"pair to bins/delonix/data/pt.po (or, if it must stay untranslated, list it "
            f"by hand in scripts/{BASELINE.name})"
        )
    for msgid in sorted(known - set(miss)):
        out.append(
            f"{BASELINE.name} still lists {msgid!r}, which is no longer missing — "
            f"run `python3 scripts/po_coverage_ratchet.py --update` in this commit"
        )
    return out


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--list", action="store_true", help="print every missing message")
    ap.add_argument("--update", action="store_true",
                    help="drop baseline entries that are no longer missing (never adds)")
    args = ap.parse_args(argv)

    miss = missing()
    base = load_baseline()
    dyn = dynamic()
    dyn_base = load_dynamic()

    if args.list:
        for msgid in sorted(miss):
            mark = "" if msgid in base else "  [NEW]"
            print(f"{miss[msgid][0]}{mark}\n    {msgid!r}")
        print(f"\n{len(miss)} missing, {len(set(miss) - set(base))} not in the baseline")
        print(f"\n--- dynamic lookups (no literal to read) ---")
        for entry in sorted(dyn):
            mark = "" if entry in dyn_base else "  [NEW]"
            print(f"{dyn[entry][0]}{mark}\n    {entry.split('  ', 1)[1]}")
        print(f"\n{len(dyn)} dynamic, {len(set(dyn) - set(dyn_base))} not in the baseline")
        return 0

    if args.update:
        kept = sorted(set(base) & set(miss))
        dropped = len(set(base)) - len(kept)
        kept_dyn = sorted(set(dyn_base) & set(dyn))
        dropped_dyn = len(set(dyn_base)) - len(kept_dyn)
        write_baseline(kept, kept_dyn)
        new = sorted(set(miss) - set(base))
        new_dyn = sorted(set(dyn) - set(dyn_base))
        print(f"{BASELINE.name}: {len(kept)} messages ({dropped} dropped), "
              f"{len(kept_dyn)} dynamic ({dropped_dyn} dropped)")
        if new or new_dyn:
            # --update never ADDS: a new entry is a decision, and the baseline's
            # diff is where a reviewer reads it.
            if new:
                print(f"NOT added ({len(new)}) — translate them, or list them by hand:")
                for msgid in new:
                    print(f"  {miss[msgid][0]}: {msgid!r}")
            if new_dyn:
                print(f"NOT added ({len(new_dyn)} dynamic) — add them by hand, with a test:")
                for entry in new_dyn:
                    print(f"  {dyn[entry][0]}: {entry}")
            return 1
        return 0

    errs = problems(miss, base) + dynamic_problems(dyn, dyn_base) + placeholder_problems()
    if errs:
        for e in errs:
            print(f"po-coverage: {e}", file=sys.stderr)
        return 1
    print(f"po-coverage: ok — {len(miss)} untranslated messages and {len(dyn)} dynamic "
          f"lookups, all named in {BASELINE.name}; every placeholder matches")
    return 0


if __name__ == "__main__":
    sys.exit(main())
