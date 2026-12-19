//! i18n via an EMBEDDED gettext (`.po`) catalog — the code source is 100%
//! English (the market standard in a public repo) and the translations live in
//! a standard `.po` file, compiled into the binary.
//!
//! Why `.po` and not inline `tr(en, pt)` pairs: the inline pair scatters the
//! translation across 30 code files (impossible to review or hand to a
//! translator), whereas a catalog is ONE file in the format that translation
//! tools (Poedit, Weblate, Crowdin) speak natively. Adding a new language =
//! adding a `.po`, zero code changes.
//!
//! A minimal in-house parser (~50 lines) instead of the `gettext` crate: the
//! project rule is not to grow the supply-chain surface for convenience (see
//! AGENTS.md, Output section) — the subset we need (msgid/msgstr with
//! continuations and escapes) fits here and has tests.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The pt_AO catalog, embedded in the binary. Regenerating entries: each new
/// UI string enters here with the EN as `msgid` — never in the code.
const PT_PO: &str = include_str!("../../data/pt.po");

fn catalog() -> &'static HashMap<String, String> {
    static CAT: OnceLock<HashMap<String, String>> = OnceLock::new();
    CAT.get_or_init(|| parse_po(PT_PO))
}

/// Translates `en` to the active language — the direct replacement for the old
/// `tr(en, pt)`: same return signature (`&'static str`, possible because the
/// catalog lives in a static `OnceLock`), but with the PT in `data/pt.po`
/// instead of scattered across the code. Without a translation (or in English),
/// it returns `en` itself — the UI never goes mute over a missing msgid.
pub fn t(en: &'static str) -> &'static str {
    if !super::output::is_pt() {
        return en;
    }
    match catalog().get(en) {
        Some(pt) if !pt.is_empty() => pt.as_str(),
        _ => en,
    }
}

/// `t()` for TEMPLATES with values: `format!` requires compile-time literals,
/// so interpolated messages translate the template and substitute the NAMED
/// placeholders afterwards (`{name}` — named on purpose: a translation may
/// reorder them, which positional `{}` don't allow).
///
///   tf("port {port} is taken by '{owner}'", &[("port", &hp), ("owner", &ow)])
pub fn tf(en: &'static str, subs: &[(&str, &str)]) -> String {
    let mut out = t(en).to_string();
    for (k, v) in subs {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// Known `#[error("...")]` wrapper templates from `delonix_model::Error`
/// (`(prefix, suffix)`) — the SAME shared `Error` type used by every engine
/// crate. BUG FIXED (gap): `t_dyn` did a single exact-string lookup against
/// the FULLY rendered `e.to_string()` — but that string is always the fixed EN
/// prefix (`"invalid argument: "`, `"no such container: "`, ...) glued to the
/// actual message. Since the catalog was seeded with just the inner message
/// (e.g. `"invalid VNI (1..16777215)"`), the wrapped text never matched
/// ANYTHING, even with a perfectly good `pt.po` entry sitting right there —
/// every engine-crate error came out in English regardless of `--l18n=pt`.
/// `Io`/`Json`/`Runtime` are deliberately excluded: their variable part is an
/// OS errno/serde message, not ours to translate.
const ERROR_WRAPPERS: &[(&str, &str)] = &[
    ("no such VM: ", " (see `delonix vm ls`)"),
    ("no such container: ", ""),
    ("container is not running: ", ""),
    ("invalid argument: ", ""),
    ("registry error: ", ""),
    ("conflict: ", ""),
    ("unavailable: ", ""),
    ("timed out: ", ""),
    ("permission denied: ", ""),
    // LAST on purpose: it is a PREFIX of the two specific ones above, and
    // `split_error_wrapper` takes the first match. It covers the GENERIC
    // `Error::NotFound` Display (`no such {0}`), whose prefix was in no wrapper
    // at all — so `no such volume x`, `no such secret x` and `no such network
    // x` all printed in English under `--l18n=pt` (measured 2026-11-22), and a
    // message whose interior WAS translated at construction came out mixed.
    ("no such ", ""),
];

/// Variant for DYNAMIC strings — the clap help and the ERROR PRINTER of
/// main.rs (messages from the ENGINE crates arrive as already-formatted text;
/// those crates can't depend on this catalog, so translation happens at
/// output). Strips a known `ERROR_WRAPPERS` prefix/suffix before the lookup
/// (translating both the wrapper and the inner message independently) so a
/// static engine message wrapped in a fixed EN template still matches its
/// `pt.po` entry; falls back to a whole-string lookup otherwise. Messages
/// with INTERPOLATED values (a container id, an errno) still don't match —
/// a known and documented limitation, since the catalog only has whole texts.
pub fn t_dyn(s: &str) -> String {
    if !super::output::is_pt() {
        return s.to_string();
    }
    if let Some((prefix, inner, suffix)) = split_error_wrapper(s) {
        return format!("{}{}{}", t_owned(prefix), t_owned(inner), t_owned(suffix));
    }
    t_owned(s)
}

/// Splits a rendered engine error into `(prefix, inner, suffix)` if it matches
/// a known [`ERROR_WRAPPERS`] template — pure (no locale/catalog involved),
/// split out of `t_dyn` so the matching logic itself is testable without
/// touching the global `output::is_pt()` state.
fn split_error_wrapper(s: &str) -> Option<(&'static str, &str, &'static str)> {
    for &(prefix, suffix) in ERROR_WRAPPERS {
        if let Some(inner) = s.strip_prefix(prefix).and_then(|r| r.strip_suffix(suffix)) {
            return Some((prefix, inner, suffix));
        }
    }
    None
}

fn t_owned(s: &str) -> String {
    if !super::output::is_pt() {
        return s.to_string();
    }
    match catalog().get(s) {
        Some(pt) if !pt.is_empty() => pt.clone(),
        _ => s.to_string(),
    }
}

/// Parser for the subset of `.po` we use: `msgid`/`msgstr` entries, with
/// continuation lines (`"..."`) and `\n`/`\"`/`\\` escapes. Comments (`#`) and
/// metadata (the header's empty msgid) are ignored.
fn parse_po(src: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let (mut id, mut val) = (String::new(), String::new());
    // 0 = outside, 1 = accumulating msgid, 2 = accumulating msgstr
    let mut state = 0u8;
    let mut flush = |id: &mut String, val: &mut String| {
        if !id.is_empty() {
            map.insert(std::mem::take(id), std::mem::take(val));
        } else {
            id.clear();
            val.clear();
        }
    };
    for line in src.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("msgid ") {
            if state == 2 {
                flush(&mut id, &mut val);
            }
            state = 1;
            id.push_str(&unquote(rest));
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            state = 2;
            val.push_str(&unquote(rest));
        } else if line.starts_with('"') {
            match state {
                1 => id.push_str(&unquote(line)),
                2 => val.push_str(&unquote(line)),
                _ => {}
            }
        } else if (line.is_empty() || line.starts_with('#')) && state == 2 {
            flush(&mut id, &mut val);
            state = 0;
        }
    }
    if state == 2 {
        flush(&mut id, &mut val);
    }
    map
}

/// Undoes the quotes and escapes of a `.po` string (`"a \"b\"\n"` → `a "b"<nl>`).
///
/// BUG FIXED: this used `trim_end_matches('"')`, which strips EVERY trailing
/// quote. A string ending in an escaped quote (`... \"chore: scaffold\""`) lost
/// the escaped one too and kept a stray backslash, so its catalog key never
/// equalled the text the code passes to `po::t`: the translation sat in
/// `pt.po` and was never used. One quote comes off each end, no more.
fn unquote(s: &str) -> String {
    let s = s.trim();
    let inner = s.strip_prefix('"').unwrap_or(s);
    let inner = inner.strip_suffix('"').unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `t()` for HELP strings: the clap derive REMOVES the trailing period of the
/// doc-comment in the short help, but in the catalog the msgids keep natural
/// punctuation — if the exact lookup fails, it tries with `.` and strips it
/// again.
fn t_help(s: &str) -> String {
    let direct = t_owned(s);
    if direct != s {
        return direct;
    }
    let with_dot = format!("{s}.");
    let translated = t_owned(&with_dot);
    if translated != with_dot {
        translated.trim_end_matches('.').to_string()
    } else {
        s.to_string()
    }
}

/// Is there a pt_AO entry for this HELP string? Asks the CATALOG directly,
/// deliberately ignoring the active language: `t_help` returns the input
/// unchanged when running in English, which would make a coverage test pass
/// for the wrong reason. Same lookup rule as `t_help` (exact, then with the
/// trailing period the clap derive strips).
///
/// Exists for one consumer — the test that walks the whole command tree and
/// fails when a help string has no translation. `#[cfg(test)]` on purpose: a
/// public helper with no production caller is exactly the shape this repo has
/// had to delete twice (`publish_port_allow`, `reap_orphan_hostfwds`).
#[cfg(test)]
pub fn has_pt_translation(s: &str) -> bool {
    let hit = |k: &str| matches!(catalog().get(k), Some(v) if !v.is_empty());
    hit(s) || hit(&format!("{s}."))
}

/// Translates the help text of an entire `clap::Command` (about/long_about of
/// each subcommand + help of each argument), recursively, via the catalog.
///
/// The clap derive freezes the help strings at compile-time; this rewrites them
/// AFTER building the `Command` and BEFORE the parse — which is what lets us
/// have the source in EN and `--l18n=pt` serving the help in Portuguese from
/// the SAME binary.
pub fn translate_help(mut cmd: clap::Command) -> clap::Command {
    if let Some(about) = cmd.get_about().map(|s| s.to_string()) {
        cmd = cmd.about(t_help(&about));
    }
    if let Some(long) = cmd.get_long_about().map(|s| s.to_string()) {
        cmd = cmd.long_about(t_help(&long));
    }
    let arg_ids: Vec<String> = cmd
        .get_arguments()
        .map(|a| a.get_id().as_str().to_string())
        .collect();
    for id in arg_ids {
        cmd = cmd.mut_arg(&id, |a| {
            let a = match a.get_help().map(|h| h.to_string()) {
                Some(h) => a.help(t_help(&h)),
                None => a,
            };
            match a.get_long_help().map(|h| h.to_string()) {
                Some(h) => a.long_help(t_help(&h)),
                None => a,
            }
        });
    }
    let sub_names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_string())
        .collect();
    for name in sub_names {
        cmd = cmd.mut_subcommand(name, translate_help);
    }
    cmd
}

/// Peeks the language in the argv/environment BEFORE the clap parse — the help
/// is generated DURING the parse, so the language has to be decided first
/// (`--l18n pt`, `--l18n=pt` or `$DELONIX_L18N`).
pub fn peek_lang() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--l18n" {
            return args.next();
        }
        if let Some(v) = a.strip_prefix("--l18n=") {
            return Some(v.to_string());
        }
    }
    std::env::var("DELONIX_L18N").ok()
}

/// `(line of the `msgid` keyword, the msgid itself)` for EVERY entry in a
/// catalog, continuation lines joined — the reading `parse_po` does just before
/// its `HashMap` swallows whatever repeats.
#[cfg(test)]
fn msgid_entries(src: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut cur: Option<(usize, String)> = None;
    let mut in_id = false;
    for (n, line) in src.lines().enumerate() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("msgid ") {
            if let Some(e) = cur.take() {
                out.push(e);
            }
            cur = Some((n + 1, unquote(rest)));
            in_id = true;
        } else if line.starts_with('"') {
            if in_id {
                if let Some((_, id)) = cur.as_mut() {
                    id.push_str(&unquote(line));
                }
            }
        } else {
            // `msgstr`, a comment or a blank line: the msgid is complete.
            in_id = false;
        }
    }
    if let Some(e) = cur.take() {
        out.push(e);
    }
    out.retain(|(_, id)| !id.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every translatable `Error` variant must have a wrapper in the table, or
    /// its message silently stays English under `--l18n=pt` — the exact gap
    /// that let `Unavailable`/`Timeout` ship untranslated when they were added.
    ///
    /// The `match` is exhaustive on purpose, like `exitcode::for_error`'s: a
    /// variant added tomorrow stops the build here and forces someone to say
    /// which half it belongs to. A `_ =>` arm would file it under «not ours to
    /// translate» without telling anyone.
    #[test]
    fn every_translatable_variant_has_a_wrapper() {
        use delonix_model::Error;

        let sample = [
            Error::NotFound("container: web".into()),
            Error::VmNotFound("dev".into()),
            Error::NotRunning("web".into()),
            Error::Invalid("bad port".into()),
            Error::Registry("401".into()),
            Error::Conflict("network 'app' already exists".into()),
            Error::Unavailable("'wg' is not available".into()),
            Error::Timeout("waiting for 2 resource(s)".into()),
            Error::PermissionDenied("OPNsense refused the API key (401)".into()),
            Error::Io(std::io::Error::other("boom")),
            Error::Runtime {
                context: "clone",
                message: "EPERM".into(),
            },
        ];

        for e in &sample {
            // Whether the variable part is OURS to translate. `Io`/`Json`/
            // `Runtime` carry an OS errno or a serde message — translating
            // those would be inventing a wording the kernel did not use.
            let ours = match e.root() {
                Error::NotFound(_)
                | Error::VmNotFound(_)
                | Error::NotRunning(_)
                | Error::Invalid(_)
                | Error::Registry(_)
                | Error::Conflict(_)
                | Error::Unavailable(_)
                | Error::Timeout(_)
                | Error::PermissionDenied(_) => true,
                Error::Io(_) | Error::Json(_) | Error::Runtime { .. } => false,
                Error::Coded { .. } => unreachable!("root() looks through the carrier"),
            };
            let rendered = e.to_string();
            let matched = split_error_wrapper(&rendered).is_some();
            assert_eq!(
                matched, ours,
                "{rendered:?}: wrapper={matched}, translatable={ours}"
            );
        }
    }

    /// The wrapper is useless without the catalog entry beside it: a template
    /// in the table with no `pt.po` msgid translates to itself, which reads as
    /// a working translation and is not one.
    #[test]
    fn every_wrapper_has_a_catalog_entry() {
        for &(prefix, _) in ERROR_WRAPPERS {
            assert!(
                catalog().contains_key(prefix),
                "wrapper {prefix:?} has no msgid in pt.po"
            );
        }
    }

    #[test]
    fn parse_po_simple_entry() {
        let m = parse_po("msgid \"hello\"\nmsgstr \"olá\"\n");
        assert_eq!(m.get("hello").map(String::as_str), Some("olá"));
    }

    #[test]
    fn parse_po_continuation_and_escapes() {
        let src = "msgid \"\"\n\"line one \\\"quoted\\\"\\n\"\n\"line two\"\nmsgstr \"\"\n\"linha um\\n\"\n\"linha dois\"\n";
        let m = parse_po(src);
        assert_eq!(
            m.get("line one \"quoted\"\nline two").map(String::as_str),
            Some("linha um\nlinha dois")
        );
    }

    #[test]
    fn parse_po_ignores_header_and_comments() {
        let src =
            "# comentário\nmsgid \"\"\nmsgstr \"meta\"\n\n# outro\nmsgid \"a\"\nmsgstr \"b\"\n";
        let m = parse_po(src);
        assert!(!m.contains_key(""));
        assert_eq!(m.get("a").map(String::as_str), Some("b"));
    }

    #[test]
    fn parse_po_keeps_an_escaped_quote_at_the_end() {
        let m = parse_po("msgid \"git commit -m \\\"x\\\"\"\nmsgstr \"ok\"\n");
        assert_eq!(
            m.get("git commit -m \"x\"").map(String::as_str),
            Some("ok"),
            "keys: {:?}",
            m.keys().collect::<Vec<_>>()
        );
    }

    /// Messages the code really emits, looked up in the EMBEDDED catalog: each
    /// had a `pt.po` entry that never matched. The two `baseline:` ones were
    /// reworded for dnf bases while `pt.po` kept the apt-only wording; the
    /// scaffold one ends in an escaped quote, which `unquote` used to eat.
    #[test]
    fn catalog_translates_the_messages_the_code_emits() {
        for en in [
            "`baseline:` needs a known base — set `distro: debian|ubuntu|rocky|fedora` \
             or `package_manager: apt|dnf`",
            "`baseline: cloud-v1` supports apt (debian/ubuntu) and dnf (rocky/fedora) bases",
            "git repository created on `main` and everything staged, but the commit needs \
             an author:\n\
             \x20 git config user.name  \"Your Name\"\n\
             \x20 git config user.email you@example.com\n\
             \x20 git commit -m \"chore: scaffold\"",
        ] {
            assert!(
                catalog().get(en).is_some_and(|pt| !pt.is_empty()),
                "no pt.po translation reaches {en:?}"
            );
        }
    }

    #[test]
    fn embedded_catalog_parses_and_has_entries() {
        // If someone breaks the data/pt.po, this test blows up BEFORE the release.
        assert!(!catalog().is_empty(), "data/pt.po empty or malformed");
    }

    /// BUG FIXED (i18n gap): `t_dyn` used to do a single exact-string lookup
    /// against the FULLY rendered engine error — but that's always a fixed EN
    /// prefix (sometimes + suffix) glued to the actual message, so it NEVER
    /// matched a `pt.po` entry seeded with just the inner text. Locks in that
    /// the wrapper-splitting recognizes every `delonix_model::Error`
    /// template it claims to, and rejects the ones deliberately excluded
    /// (`Io`/`Json`/`Runtime` — OS errno/serde text, not ours to translate).
    #[test]
    fn split_error_wrapper_recognizes_prefix_and_suffix() {
        assert_eq!(
            split_error_wrapper("no such VM: dev (see `delonix vm ls`)"),
            Some(("no such VM: ", "dev", " (see `delonix vm ls`)"))
        );
        assert_eq!(
            split_error_wrapper("no such container: web-01"),
            Some(("no such container: ", "web-01", ""))
        );
        assert_eq!(
            split_error_wrapper("invalid argument: invalid VNI (1..16777215)"),
            Some(("invalid argument: ", "invalid VNI (1..16777215)", ""))
        );
        assert_eq!(
            split_error_wrapper("registry error: HTTP 403 Forbidden"),
            Some(("registry error: ", "HTTP 403 Forbidden", ""))
        );
        assert_eq!(
            split_error_wrapper("conflict: 'web' already exists"),
            Some(("conflict: ", "'web' already exists", ""))
        );
        // Deliberately excluded: OS errno/serde text is not ours to translate.
        assert_eq!(split_error_wrapper("I/O error: disk full"), None);
        assert_eq!(split_error_wrapper("state serialisation error: EOF"), None);
        assert_eq!(
            split_error_wrapper("system call `clone` failed: EPERM"),
            None
        );
        // No known wrapper at all — falls through untouched.
        assert_eq!(split_error_wrapper("some unrelated text"), None);
    }

    /// A `msgid` written TWICE is not an error at runtime — and that is the
    /// defect. `catalog()` is a `HashMap`, so the later entry silently wins and
    /// the earlier translation becomes dead text: nobody can read it, and
    /// whoever edits that copy sees the UI not change.
    ///
    /// Measured on 2026-12-19 against `origin/develop` 4c3c212b9: 7 094 entries
    /// for 7 067 keys — 27 msgids written twice, and in 8 of them the two
    /// translations DIVERGED, so eight sentences a translator had already
    /// written could never reach a user.
    ///
    /// The count is taken FROM THE FILE, never from the map: `catalog().len()`
    /// cannot see a duplicate, which is exactly why this lived so long.
    #[test]
    fn no_msgid_is_written_twice() {
        let mut first: HashMap<&str, usize> = HashMap::new();
        let mut repeats: Vec<String> = Vec::new();
        let entries = msgid_entries(PT_PO);
        for (line, id) in &entries {
            match first.get(id.as_str()) {
                None => {
                    first.insert(id.as_str(), *line);
                }
                Some(seen) => repeats.push(format!(
                    "  line {line} repeats the msgid first defined on line {seen}: {:?}",
                    id.chars().take(60).collect::<String>()
                )),
            }
        }
        assert!(
            repeats.is_empty(),
            "{} msgid(s) are defined more than once in data/pt.po, so the catalog keeps \
             only the LAST translation of each and the others are dead text. Delete the \
             repeat and point both call sites at the surviving entry:\n{}",
            repeats.len(),
            repeats.join("\n")
        );
        // The file and the map must now agree on how many messages there are:
        // if they ever disagree again, a translation went missing in silence.
        assert_eq!(
            entries.len(),
            catalog().len(),
            "the file holds {} entries but the catalog only {} — a msgid is written \
             twice somewhere the loop above failed to name",
            entries.len(),
            catalog().len()
        );
    }

    /// The reader itself: a msgid continuation JOINS, a msgstr continuation does
    /// not leak into the next key, and a repeat is still reported with its own
    /// line — without these three the gate above could pass while blind.
    #[test]
    fn msgid_entries_joins_continuations_and_still_sees_a_repeat() {
        let src = "msgid \"a\"\nmsgstr \"x\"\n\nmsgid \"b\"\n\" tail\"\nmsgstr \"y\"\n\"more\"\n\nmsgid \"a\"\nmsgstr \"z\"\n";
        let got = msgid_entries(src);
        assert_eq!(
            got,
            vec![
                (1, "a".to_string()),
                (4, "b tail".to_string()),
                (9, "a".to_string())
            ]
        );
    }
}
