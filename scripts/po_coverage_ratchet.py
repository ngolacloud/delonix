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

So this gate reads the call sites. It takes every STRING LITERAL passed as the
first argument of `po::t(` / `po::tf(` (and of a bare `t(` / `tf(` in a file that
imports them from `po`), decodes it as Rust does, and looks it up in `pt.po`
parsed the way `po.rs::parse_po` parses it. A message with no entry, or with an
empty `msgstr` (which `po::t` also treats as missing), is MISSING.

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

PLACEHOLDERS, checked with no baseline (all three were zero when this was
added, 2026-12-07, so any hit is new). `tf` substitutes `{name}` by plain text
replacement, after the lookup, so each of these prints wrong with no error:
  * a `tf` call whose keys are not exactly the `{placeholders}` of its msgid — a
    placeholder with no key prints as `{name}`; a key with no placeholder is a
    value the user never sees; a key given twice substitutes only the first value;
  * a `tf` call whose second argument is not a literal `&[("key", value), ...]`
    slice: its keys cannot be read, so the first check cannot be made;
  * a `pt.po` entry whose msgstr does not carry the same `{placeholders}` as its
    msgid — the translation drops a value, or prints a `{name}` nobody fills;
  * a `po::t` literal containing a `{placeholder}`: `t` substitutes nothing, so
    the braces reach the user. It should be `tf`.

What it does NOT see, on purpose: strings that reach the catalog through
`po::t_dyn` (engine-crate errors rendered at output) or `translate_help` (clap
help), whose text is built at run time. So a `pt.po` entry that no literal uses
is not reported as orphaned — it may be serving one of those paths.

  python3 scripts/po_coverage_ratchet.py            # the gate
  python3 scripts/po_coverage_ratchet.py --list     # every missing message, with where
  python3 scripts/po_coverage_ratchet.py --update   # drop entries that are no longer missing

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

SCHEMA = 1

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


_PLACEHOLDER = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")


def placeholders(s: str) -> set[str]:
    """The `{name}` placeholders `tf` would substitute in `s`."""
    return set(_PLACEHOLDER.findall(s))


def _subs_keys(toks: list, k: int) -> list[str] | None:
    """The keys of the `&[("key", value), ...]` slice that is the second argument
    of the call whose `(` is `toks[k]`, in order; None when that argument is not
    such a literal slice (a variable, a function call), so the keys are unknown."""
    j = k + 1  # the msgid literal
    if j + 3 >= len(toks) or toks[j + 1][1] != "," or toks[j + 2][1] != "&" or toks[j + 3][1] != "[":
        return None
    stack, keys = ["(", "["], []
    j += 4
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


def _calls(path: Path, src: str):
    """Yield (fn, msgid, "file:line", keys) for every lookup call with a literal
    first argument; keys is `_subs_keys` for `tf`, None for `t`."""
    rel = path.relative_to(ROOT).as_posix()
    bare = bare_imports(src)
    toks = list(tokens(src))
    for k, (kind, val, line) in enumerate(toks):
        if kind != "ident" or val not in LOOKUP_FNS:
            continue
        if k + 2 >= len(toks) or toks[k + 1][1] != "(" or toks[k + 2][0] != "str":
            continue
        prev = toks[k - 1][1] if k else ""
        qualified = prev == "::" and k >= 2 and toks[k - 2][1] == "po"
        if not qualified and not (val in bare and prev not in ("::", ".", "fn")):
            continue
        keys = _subs_keys(toks, k + 1) if val == "tf" else None
        yield (val, toks[k + 2][1], f"{rel}:{toks[k + 2][2]}", keys)


def call_sites(path: Path, src: str) -> list[tuple[str, str]]:
    """(msgid, "file:line") for every literal first argument of a lookup call."""
    return [(msgid, where) for _, msgid, where, _ in _calls(path, src)]


def placeholder_problems() -> list[str]:
    """The three placeholder checks of the module docstring; no baseline."""
    out = []
    for path in sorted(SRC.rglob("*.rs")):
        src = path.read_text(encoding="utf-8")
        for fn, msgid, where, keys in _calls(path, src):
            want = placeholders(msgid)
            if fn == "t":
                if want:
                    out.append(
                        f"{where}: po::t({msgid!r}) carries {_fmt(want)} but `t` substitutes "
                        f"nothing, so the braces reach the user — use po::tf with those keys"
                    )
                continue
            if keys is None:
                out.append(
                    f"{where}: po::tf({msgid!r}, …) — the second argument is not a literal "
                    f"`&[(\"key\", value), ...]` slice, so this gate cannot check its keys "
                    f"against the msgid's placeholders; write the slice inline"
                )
                continue
            dup = sorted({x for x in keys if keys.count(x) > 1})
            unfilled, unused = want - set(keys), set(keys) - want
            if unfilled:
                out.append(f"{where}: po::tf({msgid!r}) has no key for {_fmt(unfilled)} — it prints literally")
            if unused:
                out.append(f"{where}: po::tf({msgid!r}) passes {_fmt(unused)}, which the msgid never shows")
            if dup:
                out.append(f"{where}: po::tf({msgid!r}) passes {_fmt(dup)} more than once — only the first is used")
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


def _fmt(names) -> str:
    return ", ".join("{" + n + "}" for n in sorted(names))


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


def load_baseline() -> list[str]:
    if not BASELINE.exists():
        return []
    data = json.loads(BASELINE.read_text(encoding="utf-8"))
    if data.get("schema") != SCHEMA:
        raise SystemExit(f"{BASELINE.name}: schema {data.get('schema')!r}, expected {SCHEMA}")
    return list(data.get("missing", []))


def write_baseline(entries: list[str]) -> None:
    data = {"schema": SCHEMA, "missing": sorted(set(entries))}
    BASELINE.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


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

    if args.list:
        for msgid in sorted(miss):
            mark = "" if msgid in base else "  [NEW]"
            print(f"{miss[msgid][0]}{mark}\n    {msgid!r}")
        print(f"\n{len(miss)} missing, {len(set(miss) - set(base))} not in the baseline")
        return 0

    if args.update:
        kept = sorted(set(base) & set(miss))
        dropped = len(set(base)) - len(kept)
        write_baseline(kept)
        new = sorted(set(miss) - set(base))
        print(f"{BASELINE.name}: {len(kept)} entries ({dropped} dropped)")
        if new:
            print(f"NOT added ({len(new)}) — translate them, or list them by hand:")
            for msgid in new:
                print(f"  {miss[msgid][0]}: {msgid!r}")
            return 1
        return 0

    errs = problems(miss, base) + placeholder_problems()
    if errs:
        for e in errs:
            print(f"po-coverage: {e}", file=sys.stderr)
        return 1
    print(
        f"po-coverage: ok — {len(miss)} untranslated messages, all named in {BASELINE.name}; "
        f"every placeholder matches"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
