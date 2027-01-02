//! Shared CLI output layer — tables (`ls`, `docker ps` style) and detail
//! blocks (`describe`, `kubectl describe` style).
//!
//! Before this, each command group printed with `println!` and hardcoded
//! widths (`{:<20}`), which misaligned the whole table as soon as a name or an
//! image exceeded the guessed width. [`Table`] measures the columns by the
//! real content before printing.
//!
//! **No new dependencies**: this repo is public and today has no table/color/
//! date crate in the tree (`comfy-table`, `tabled`, `chrono`, …). A column
//! aligner and a `localtime_r` are too small to justify growing the
//! supply-chain surface of a container runtime.

use super::kinds as k;

/// Gap between columns, like in `docker ps`.
const GAP: usize = 3;

// ---------------------------------------------------------------------------
// Output format (ADR-0005) — `-o/--output <table|json>` for listing commands
// ---------------------------------------------------------------------------

/// Output format shared by every listing command, so `-o json` behaves
/// identically everywhere. `table` (default) is the human view; `json` is the
/// machine view (stable, language-independent field names — see ADR-0005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
}

thread_local! {
    static ONLY_NAMED: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs a listing so that [`print_json`] keeps only the elements of these
/// names: `get <kind> <name> -o json` is that Kind's list, narrowed.
pub fn only_named<R>(names: &[String], list: impl FnOnce() -> R) -> R {
    ONLY_NAMED.set(Some(names.to_vec()));
    let out = list();
    ONLY_NAMED.set(None);
    out
}

/// The elements of `all` named in `names`, in that order; a name that is not
/// there is an error, and so is a list whose elements have no `name`.
fn pick_named(
    all: serde_json::Value,
    names: &[String],
) -> delonix_model::Result<serde_json::Value> {
    let all = all.as_array().cloned().unwrap_or_default();
    if all.iter().any(|i| !i["name"].is_string()) {
        return Err(delonix_model::Error::Invalid(
            "this listing has no JSON for one resource: take it from the whole list, without a name"
                .into(),
        ));
    }
    let mut out = Vec::new();
    for name in names {
        let found: Vec<_> = all.iter().filter(|i| i["name"] == **name).collect();
        if found.is_empty() {
            return Err(delonix_model::Error::NotFound(format!("resource: {name}")));
        }
        out.extend(found.into_iter().cloned());
    }
    Ok(out.into())
}

/// Prints `items` as a pretty JSON **array** (one element per resource, `[]` when
/// empty) — the ADR-0005 contract for `-o json`. Newline-terminated, no human
/// chrome, safe to pipe into `jq`.
pub fn print_json<T: serde::Serialize>(items: &[T]) -> delonix_model::Result<()> {
    let bad = |e| delonix_model::Error::Invalid(format!("json output: {e}"));
    let named = ONLY_NAMED.with_borrow(Clone::clone);
    let s = match named {
        None => serde_json::to_string_pretty(items).map_err(bad)?,
        Some(names) => {
            let all = serde_json::to_value(items).map_err(bad)?;
            serde_json::to_string_pretty(&pick_named(all, &names)?).map_err(bad)?
        }
    };
    println!("{s}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Color
// ---------------------------------------------------------------------------

/// ANSI codes. Just these: a CLI that uses half a palette ends up with each
/// command inventing its own convention.
pub mod color {
    pub const RESET: &str = "\x1b[0m";
    pub const CYAN: &str = "\x1b[36m"; // info
    pub const YELLOW: &str = "\x1b[33m"; // warning
    pub const RED: &str = "\x1b[31m"; // error
    pub const GRAY: &str = "\x1b[90m"; // secondary (timestamps, details)
    pub const GREEN: &str = "\x1b[32m"; // a step that finished
    pub const BLUE: &str = "\x1b[34m"; // work in flight, healthy
                                       // 256-color orange — the 8-color table has no orange and YELLOW is taken
                                       // by warnings; terminals without 256-color support are rare enough (and
                                       // degrade by ignoring the sequence) that a real "slow but alive" tint wins.
    pub const ORANGE: &str = "\x1b[38;5;208m"; // work in flight, stalled
    pub const BOLD: &str = "\x1b[1m";
}

/// Is color enabled on stderr?
///
/// Three conditions, all required: it's a terminal (in a pipe/file the ANSI
/// codes become garbage that `grep`/`tee`/CI would capture), `NO_COLOR` is unset
/// (<https://no-color.org>, the convention every CLI should honor), and `TERM`
/// is not `dumb`.
pub fn color_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        // SAFETY: isatty has no preconditions; 2 = stderr.
        let tty = unsafe { libc::isatty(2) } == 1;
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let dumb = std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
        tty && !no_color && !dumb
    })
}

fn paint(c: &str, s: &str) -> String {
    if color_enabled() {
        format!("{c}{s}{}", color::RESET)
    } else {
        s.to_string()
    }
}

// ---- i18n -----------------------------------------------------------------
//
// The runtime is PUBLIC and open source — output is **English by default** (what
// an international user expects from a CLI). `--l18n=pt` (or `DELONIX_L18N=pt`)
// switches to Angolan Portuguese. The locale is global and immutable once set at
// startup (`set_lang`, once, in `main`); an `AtomicU8` suffices and is lock-free.

static LANG: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0); // 0=en, 1=pt

/// Sets the locale from the `--l18n` flag / `$DELONIX_L18N` value.
/// Anything that isn't `pt*` stays English (the safe default).
pub fn set_lang(s: &str) {
    let is_pt = matches!(
        s.trim().to_lowercase().as_str(),
        "pt" | "pt_ao" | "pt-ao" | "pt_pt" | "pt-pt"
    );
    LANG.store(is_pt as u8, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_pt() -> bool {
    LANG.load(std::sync::atomic::Ordering::Relaxed) == 1
}

// (the old inline `tr(en, pt)` died in favor of the `data/pt.po` catalog —
// see `cmd::po::t`; the pairs scattered across the code were untranslatable by
// tooling and impossible to review in a single place.)

fn label_warn() -> &'static str {
    super::po::t("warning")
}
fn label_error() -> &'static str {
    super::po::t("error")
}

/// An informational message (cyan).
pub fn info(msg: &str) {
    eprintln!("{} {msg}", paint(color::CYAN, "info")); // "info" is the same in EN/PT
}

/// A warning (yellow): it worked, but there's something the user should know.
pub fn warn(msg: &str) {
    eprintln!("{} {msg}", paint(color::YELLOW, label_warn()));
}

/// An error (red).
pub fn error(msg: &str) {
    eprintln!("{} {msg}", paint(color::RED, label_error()));
}

/// An engine failure: the label carries its dictionary code (ADR-0043), so the
/// number survives whatever language the message was printed in —
/// `error[DX-4501] no such VM: dev`. `delonix explain DX-4501` says the rest.
pub fn engine_error(e: &delonix_model::Error) {
    eprintln!(
        "{} {}",
        paint(color::RED, &coded_label(e)),
        super::po::t_dyn(&e.to_string())
    );
    for line in error_context_lines(e) {
        eprintln!("  {}", dim(&line));
    }
}

/// The ADR-0059 D5 fields a failure carries besides its message, one per
/// line, in the envelope's order: the reason of a network-block code, then the
/// context the raiser gave. Empty for every failure that has neither, so the
/// error line of everything else is unchanged.
pub fn error_context_lines(e: &delonix_model::Error) -> Vec<String> {
    use super::po::{t, tf};
    let mut out = Vec::new();
    if let Some(r) = delonix_model::codes::reason(e.number()) {
        out.push(tf("reason: {value}", &[("value", r.slug())]));
    }
    if let Some(c) = e.context() {
        for (label, value) in [
            (t("provider"), &c.provider),
            (t("role"), &c.role),
            (t("capability"), &c.capability),
            (t("step"), &c.step),
            (t("plan digest"), &c.plan_digest),
            (t("cause"), &c.cause),
        ] {
            if let Some(v) = value {
                out.push(format!("{label}: {v}"));
            }
        }
    }
    out
}

/// `error[DX-4501]` — the label [`engine_error`] prints, without colour.
pub fn coded_label(e: &delonix_model::Error) -> String {
    format!(
        "{}[{}]",
        label_error(),
        delonix_model::codes::label(e.number())
    )
}

/// Secondary text (gray) — for details that shouldn't compete with the message.
pub fn dim(s: &str) -> String {
    paint(color::GRAY, s)
}

pub fn bold(s: &str) -> String {
    paint(color::BOLD, s)
}

/// Table aligned by content: columns take the width of the widest cell
/// (including the header). The last column never gets right padding, so it
/// doesn't leave trailing spaces at the end of a line.
pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    /// Indices of the right-aligned columns (numbers).
    right: Vec<usize>,
}

/// What a NAMESPACE cell says, for every listing that has one.
///
/// `default` becomes a dash when nobody asked for a namespace, so
/// [`Table::drop_uninformative`] removes the whole column on a host that uses
/// none — printing `default` on every row is a column of noise.
///
/// **Unless the operator named a namespace**: then it prints verbatim, because
/// dropping it would remove the one thing `--namespace default` was run to see.
/// Filtering is also the only way to read the value off a listing whose column
/// hides itself.
///
/// One owner for the rule, and not a copy in each of the six listings that have
/// the column: they have to agree, and the day one of them is edited is the day
/// the same host reads two different ways depending on which command was typed
/// — the discipline `fw_rule_tail` already enforces.
pub fn namespace_cell(namespace: &str, filtered: bool) -> String {
    if !filtered && (namespace.is_empty() || namespace == "default") {
        "-".to_string()
    } else if namespace.is_empty() {
        "default".to_string()
    } else {
        namespace.to_string()
    }
}

impl Table {
    pub fn new(headers: &[&str]) -> Self {
        Self {
            headers: headers.iter().map(|h| h.to_string()).collect(),
            rows: Vec::new(),
            right: Vec::new(),
        }
    }

    /// Right-aligns column `idx` (for sizes/counts).
    pub fn right_align(mut self, idx: usize) -> Self {
        self.right.push(idx);
        self
    }

    /// Drops every column whose rows say nothing — all `-`, or all empty.
    ///
    /// A listing gets richer by ANSWERING more questions, not by carrying more
    /// columns: on a host with no GPU passthrough and no cluster nodes, `GPU`
    /// and `ROLE` are two full columns of dashes, and the width they take is
    /// width the useful columns do not get. Where those VMs exist, the columns
    /// come back on their own.
    ///
    /// Rules that keep it from surprising anyone: the FIRST column is never
    /// dropped (it is the identity — a table with no name column is not a
    /// shorter table, it is an unreadable one), and a table with no rows drops
    /// nothing (no rows is not evidence that a column is uninformative; the
    /// header is the only thing an empty `ls` has to say).
    ///
    /// The TABLE only. `-o json` keeps every field always — it is the stable
    /// surface (ADR-0005) and a field that came and went with the host's
    /// contents would be unusable for automation, which is the opposite of what
    /// this does for a human.
    pub fn drop_uninformative(mut self) -> Self {
        if self.rows.is_empty() {
            return self;
        }
        let keep: Vec<bool> = (0..self.headers.len())
            .map(|i| {
                i == 0
                    || self.rows.iter().any(|r| {
                        let c = r.get(i).map(|s| s.trim()).unwrap_or("");
                        !c.is_empty() && c != "-"
                    })
            })
            .collect();
        fn keep_only(cells: &[String], keep: &[bool]) -> Vec<String> {
            cells
                .iter()
                .zip(keep)
                .filter(|(_, k)| **k)
                .map(|(c, _)| c.clone())
                .collect()
        }
        self.headers = keep_only(&self.headers, &keep);
        self.rows = self.rows.iter().map(|r| keep_only(r, &keep)).collect();
        // The right-aligned indices refer to the OLD positions; renumber them
        // against the kept ones, or a dropped column silently shifts the
        // alignment onto its neighbour.
        let mut new_idx = vec![usize::MAX; keep.len()];
        let mut n = 0;
        for (i, k) in keep.iter().enumerate() {
            if *k {
                new_idx[i] = n;
                n += 1;
            }
        }
        self.right = self
            .right
            .iter()
            .filter_map(|i| new_idx.get(*i).copied())
            .filter(|i| *i != usize::MAX)
            .collect();
        self
    }

    pub fn row(&mut self, cells: Vec<String>) {
        debug_assert_eq!(
            cells.len(),
            self.headers.len(),
            "row with a different arity than the header"
        );
        self.rows.push(cells);
    }

    /// Prints the header and the rows. An `ls` with no results prints only the
    /// header — which is what `docker ps` does, telling the user the command
    /// ran and found nothing (instead of ambiguous silence).
    pub fn print(&self) {
        let widths = self.widths();
        println!("{}", self.render(&self.headers, &widths));
        for r in &self.rows {
            println!("{}", self.render(r, &widths));
        }
    }

    /// Like `print`, but returns the whole table (header + rows) as a String —
    /// to compose inside another output (e.g. `dash` puts the table in a panel).
    pub fn render_all(&self) -> String {
        let widths = self.widths();
        let mut out = String::new();
        out.push_str(&self.render(&self.headers, &widths));
        out.push('\n');
        for r in &self.rows {
            out.push_str(&self.render(r, &widths));
            out.push('\n');
        }
        out
    }

    fn widths(&self) -> Vec<usize> {
        let mut w: Vec<usize> = self.headers.iter().map(|h| display_width(h)).collect();
        for r in &self.rows {
            for (i, c) in r.iter().enumerate() {
                w[i] = w[i].max(display_width(c));
            }
        }
        w
    }

    fn render(&self, cells: &[String], widths: &[usize]) -> String {
        let mut out = String::new();
        let last = cells.len().saturating_sub(1);
        for (i, c) in cells.iter().enumerate() {
            let pad = widths[i].saturating_sub(display_width(c));
            if self.right.contains(&i) {
                out.push_str(&" ".repeat(pad));
                out.push_str(c);
            } else {
                out.push_str(c);
                // The last column gets no right padding.
                if i != last {
                    out.push_str(&" ".repeat(pad));
                }
            }
            if i != last {
                out.push_str(&" ".repeat(GAP));
            }
        }
        out
    }
}

/// Width in terminal columns, approximated by the number of `char`s (not
/// bytes — a name with accents would count double in `len()`). Does not handle
/// double-width CJK or emoji; container/image names are ASCII in practice and
/// it's not worth a `unicode-width` dependency for it.
fn display_width(s: &str) -> usize {
    s.chars().count()
}

/// Image reference to SHOW to a human.
///
/// A digest-pinned reference (`kindest/node:v1.34.0@sha256:7416a61b…`, 84
/// chars) is what the engine needs — reproducibility — but in a table it just
/// pushes all the columns off the screen and the digest says nothing to the
/// reader. With a tag present, the `@sha256:…` is redundant for reading
/// purposes: `kindest/node:v1.34.0` is shown.
///
/// **Without a tag** (`repo@sha256:…`) the digest is the ONLY identification
/// left — there it's shortened, but never thrown away: `repo@sha256:7416a61b`.
pub fn display_ref(reference: &str) -> String {
    let Some((before, digest)) = reference.split_once("@sha256:") else {
        return reference.to_string();
    };
    // `repo:tag@sha256:…` → the tag identifies; the digest is noise in the table.
    // Careful: a `:` in the host with a port (`reg:5000/img`) is not a tag — the
    // tag comes after the LAST '/'.
    let has_tag = before
        .rsplit('/')
        .next()
        .map(|last| last.contains(':'))
        .unwrap_or(false);
    if has_tag {
        return before.to_string();
    }
    let short: String = digest.chars().take(8).collect();
    format!("{before}@sha256:{short}")
}

/// Truncates with an ellipsis (`…`) if it exceeds `max` — for COMMAND/PORTS,
/// which can be arbitrarily long and used to blow up the table.
pub fn truncate(s: &str, max: usize) -> String {
    if display_width(s) <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Detail block in `kubectl describe` style: a fixed-width key column,
/// indented sections, bulleted lists.
pub struct Describe {
    lines: Vec<String>,
}

/// Width of the key column — the same as `kubectl describe`.
const KEY_W: usize = 16;

impl Describe {
    pub fn new() -> Self {
        Self { lines: Vec::new() }
    }

    /// `Key:          value`
    pub fn field(&mut self, key: &str, val: impl AsRef<str>) -> &mut Self {
        let k = format!("{key}:");
        // A key that FILLS the column used to weld itself to the value:
        // `{k:<16}` pads up to 16 columns and never past them, so a key of 15
        // characters (`Default backend:`) and any longer one printed with no
        // space at all before the value. Measured on 2026-12-19 on
        // `telemetry probe` against the local stack, where the key is the
        // exporter id: `prometheus_remote_write/prometheus:1 record(s) left`.
        // One space is the FLOOR, and the floor is all that changes — a key
        // that already fits keeps the exact column it had, which is why no
        // other command's output moves.
        let w = KEY_W.max(k.chars().count() + 1);
        self.lines.push(format!("{k:<w$}{}", val.as_ref()));
        self
    }

    /// Optional field: omitted entirely when it's `None` (`kubectl` does the
    /// same — it doesn't pollute the detail with `<none>` for everything that
    /// doesn't apply).
    pub fn field_opt(&mut self, key: &str, val: Option<impl AsRef<str>>) -> &mut Self {
        if let Some(v) = val {
            self.field(key, v.as_ref());
        }
        self
    }

    /// Section header (`Mounts:`), whose content comes indented by
    /// [`Describe::item`].
    pub fn section(&mut self, key: &str) -> &mut Self {
        self.lines.push(format!("{key}:"));
        self
    }

    /// Section with a list; when empty it prints `<none>` on the same line, so
    /// the reader can tell "has none" apart from "I forgot to show it".
    pub fn list(&mut self, key: &str, items: &[String]) -> &mut Self {
        if items.is_empty() {
            return self.field(key, "<none>");
        }
        self.section(key);
        for i in items {
            self.item(i);
        }
        self
    }

    /// Indented line within a section.
    pub fn item(&mut self, val: impl AsRef<str>) -> &mut Self {
        self.lines.push(format!("  {}", val.as_ref()));
        self
    }

    /// Indented key/value pair within a section.
    pub fn sub(&mut self, key: &str, val: impl AsRef<str>) -> &mut Self {
        let k = format!("{key}:");
        self.lines.push(format!(
            "  {k:<w$}{v}",
            k = k,
            v = val.as_ref(),
            w = KEY_W - 2
        ));
        self
    }

    /// Like [`Describe::sub`], but omitted entirely when it's `None`.
    pub fn sub_opt(&mut self, key: &str, val: Option<impl AsRef<str>>) -> &mut Self {
        if let Some(v) = val {
            self.sub(key, v.as_ref());
        }
        self
    }

    pub fn print(&self) {
        for l in &self.lines {
            println!("{l}");
        }
    }
}

/// A single-line download progress bar, rewritten with `\r` (only on a tty;
/// outside a terminal — pipes/CI — it prints nothing, so as not to flood the
/// logs with progress lines). `done`/`total` in bytes; an absent `total`
/// (response without Content-Length) shows only the bytes already read.
///
/// Cheap to call for each chunk: the actual drawing is done by the caller,
/// which should throttle the frequency (see `image::push_progress_bar`);
/// here we only format.
///
/// The line is cut to the terminal's width ([`fit_width`]): `\r\x1b[K` only
/// clears the LAST visual row, so a line that wrapped left its first row
/// behind on every repaint — a long label (`[vm pull] ghcr.io/…:tag`)
/// stacked one new line per update instead of redrawing in place. And no
/// ETA: this is a free function with no clock, and the one it printed
/// assumed two seconds had always elapsed (`remaining / (done / 2)`), a
/// number that was never true.
pub fn progress_bar(label: &str, done: u64, total: Option<u64>) {
    if !color_enabled() {
        return;
    }
    const WIDTH: usize = 20;
    const SPINNERS: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

    // Spinner frame based on done bytes (cycles through frames)
    let spinner = SPINNERS[((done / (1024 * 1024)) as usize) % SPINNERS.len()];

    match total {
        Some(t) if t > 0 => {
            let frac = (done as f64 / t as f64).clamp(0.0, 1.0);
            let filled = (frac * WIDTH as f64).round() as usize;
            let bar: String = "█".repeat(filled) + &"░".repeat(WIDTH - filled);
            let line = format!(
                "{spinner} {label}  {bar}  {:>3}%  {} / {}",
                (frac * 100.0) as u32,
                fmt_size(done),
                fmt_size(t)
            );
            eprint!("\r\x1b[K{}", fit_width(&line, line_budget()));
        }
        _ => {
            let line = format!("{spinner} {label}  {} downloaded", fmt_size(done));
            eprint!("\r\x1b[K{}", fit_width(&line, line_budget()));
        }
    }
    use std::io::Write;
    let _ = std::io::stderr().flush();
}

/// The terminal's width in columns: stderr's window size (where progress is
/// drawn), else `$COLUMNS`, else 80. Asked on every redraw, so a resized
/// window is honoured from the next frame.
fn term_cols() -> usize {
    // SAFETY: `ws` is a zeroed `winsize` (all-integer C struct) that
    // `TIOCGWINSZ` fills; fd 2 is stderr, and a failed ioctl leaves it zeroed.
    let cols = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(2, libc::TIOCGWINSZ, &mut ws) == 0 {
            ws.ws_col as usize
        } else {
            0
        }
    };
    if cols > 0 {
        return cols;
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.trim().parse().ok())
        .filter(|&c: &usize| c > 0)
        .unwrap_or(80)
}

/// The widest a redrawn progress line may be: one column short of the
/// terminal, so the line never lands on the last column (where some
/// terminals wrap at once instead of deferring) and a repaint always
/// covers exactly the rows it drew.
fn line_budget() -> usize {
    term_cols().saturating_sub(1).max(1)
}

/// `line` cut to at most `cols` VISIBLE columns, the cut marked with `…`.
/// ANSI escape sequences (`\x1b[…m`) pass through without counting, and a
/// cut line ends with a reset so a colour opened before the cut does not
/// bleed into the next one. One column per char: the bar and status glyphs
/// (`█░⠋✔✗`) are single-width, and so are digests and sizes.
pub fn fit_width(line: &str, cols: usize) -> String {
    let mut visible = 0usize;
    let mut chars = line.chars().peekable();
    let mut out = String::with_capacity(line.len());
    let mut styled = false;
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC '[' params… final byte in '@'..='~'.
            out.push(c);
            if chars.peek() == Some(&'[') {
                out.push(chars.next().unwrap_or('['));
                for d in chars.by_ref() {
                    out.push(d);
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            styled = true;
            continue;
        }
        // Does what remains (this char included) still fit?
        if visible + 1 > cols || (visible + 1 == cols && has_visible(chars.clone())) {
            if cols > 0 {
                out.push('…');
            }
            if styled {
                out.push_str("\x1b[0m");
            }
            return out;
        }
        out.push(c);
        visible += 1;
    }
    out
}

/// Whether `rest` still holds a printable char (escape sequences skipped).
fn has_visible(mut rest: std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    while let Some(c) = rest.next() {
        if c != '\x1b' {
            return true;
        }
        if rest.peek() == Some(&'[') {
            rest.next();
            for d in rest.by_ref() {
                if ('@'..='~').contains(&d) {
                    break;
                }
            }
        }
    }
    false
}

/// The visible width of `line`: chars outside ANSI escape sequences.
#[cfg(test)]
fn visible_width(line: &str) -> usize {
    let mut n = 0;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            n += 1;
        } else if it.peek() == Some(&'[') {
            it.next();
            for d in it.by_ref() {
                if ('@'..='~').contains(&d) {
                    break;
                }
            }
        }
    }
    n
}

/// Closes the [`progress_bar`] line (clears it and emits the `\n`), on a tty.
pub fn progress_done() {
    if color_enabled() {
        eprintln!("\r\x1b[K");
    }
}

/// Multi-line, `docker pull`-style layer progress: one line per layer (short
/// digest, bar, bytes, state), the whole block redrawn in place with
/// cursor-up. The familiar experience `docker pull` trained everyone on —
/// which layers are already local, which are in flight, how big each one is —
/// instead of [`progress_bar`]'s single aggregate line, which with layers
/// downloading in PARALLEL could only ever show one of them at a time.
///
/// Same tty contract as [`progress_bar`]: outside a terminal (pipes/CI) it
/// draws NOTHING — the engine's tracing lines are the log story there.
///
/// Also the block of `vm image pull` (one line per layer of the VM artifact:
/// the qcow2, the kernel, the initrd) and of `vm image push`, whose
/// [`PullEvent::Uploading`](delonix_oci::registry::PullEvent::Uploading)
/// ticks draw the same bar and settle on «push complete». Every line is cut
/// to the terminal's width ([`fit_width`]): the cursor-up repaint counts one
/// row per line, and a line that wrapped would leave its extra row behind.
///
/// Interior `Mutex` because the pull downloads layers in parallel and every
/// worker reports through the same `Sync` callback (see
/// `delonix_oci::registry::PullEventCb`); the lock is per progress tick, and
/// most ticks leave without drawing (throttled below).
pub struct PullRenderer {
    state: std::sync::Arc<std::sync::Mutex<PullState>>,
    /// Tells the stall ticker to exit; see [`PullRenderer::new`].
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ticker: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct PullState {
    rows: Vec<PullRow>,
    /// digest → index in `rows`, so a `Downloading` tick finds its line.
    index: std::collections::HashMap<String, usize>,
    /// Lines currently on screen (0 before the first draw).
    drawn: usize,
    last_draw: Option<std::time::Instant>,
    /// A change the screen does not show yet (a throttled byte tick).
    dirty: bool,
}

struct PullRow {
    /// `sha256:` stripped, 12 hex chars — the id `docker pull` shows.
    short: String,
    state: RowState,
    /// Byte count at the last tick that actually ADVANCED, and when it did.
    /// A `Downloading` row whose bytes have not moved for
    /// [`PULL_STALL_AFTER`] renders orange instead of blue — the eye is told
    /// "slow but alive" without a single word of text.
    last_done: u64,
    last_advance: std::time::Instant,
    /// Bytes went UP for this layer (a push): it settles on «push complete»,
    /// not «download complete».
    upload: bool,
}

enum RowState {
    Queued {
        size: u64,
    },
    Downloading {
        done: u64,
        total: Option<u64>,
    },
    Exists,
    Done,
    /// The pull aborted while this layer was still queued or in flight.
    Failed,
}

/// How long a layer's bytes may sit still before its line turns orange.
/// Long enough that a registry hiccup or a TCP slow-start doesn't flicker,
/// short enough that a genuinely wedged download is flagged before the user
/// starts doubting the terminal.
const PULL_STALL_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// The stall ticker's period. Byte events already redraw the block; this only
/// bounds how late a COLOR change (healthy→stalled) can appear when the
/// network goes completely quiet — the one moment no event will ever arrive.
const PULL_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// How a redraw-worthy tick is told apart from the flood: layer-state
/// transitions always draw; byte ticks draw at most every 80ms (12 fps is
/// smooth to the eye, and a 64 KiB-chunk callback would otherwise redraw the
/// whole block thousands of times per second).
const PULL_REDRAW_EVERY: std::time::Duration = std::time::Duration::from_millis(80);

impl Default for PullRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl PullRenderer {
    pub fn new() -> Self {
        let state = std::sync::Arc::new(std::sync::Mutex::new(PullState {
            rows: Vec::new(),
            index: std::collections::HashMap::new(),
            drawn: 0,
            last_draw: None,
            dirty: false,
        }));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The stall ticker. Every redraw so far was EVENT-driven — but the
        // moment that matters most for the orange state is a network gone
        // completely quiet, when no event will ever arrive to trigger the
        // repaint. A tiny thread redraws while anything is still in flight;
        // `finish`/`abort` stop and join it BEFORE the final frame, so no
        // stray repaint can ever land after other output took the cursor.
        let ticker = if color_enabled() {
            let state = std::sync::Arc::clone(&state);
            let stop = std::sync::Arc::clone(&stop);
            Some(std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(PULL_TICK);
                    let mut st = state.lock().unwrap();
                    if st
                        .rows
                        .iter()
                        .any(|r| matches!(r.state, RowState::Downloading { .. }))
                    {
                        st.redraw();
                    }
                }
            }))
        } else {
            None
        };
        PullRenderer {
            state,
            stop,
            ticker: std::sync::Mutex::new(ticker),
        }
    }

    /// Stops and joins the stall ticker (≤ one [`PULL_TICK`] of wait).
    /// Idempotent — `finish` and `abort` both funnel through here.
    fn stop_ticker(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.ticker.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Feed one engine event. Structural events (a new layer line, a layer
    /// finishing) redraw immediately; byte ticks are throttled.
    pub fn handle(&self, ev: delonix_oci::registry::PullEvent<'_>) {
        use delonix_oci::registry::PullEvent;
        let mut st = self.state.lock().unwrap();
        match ev {
            PullEvent::Queued { digest, size } => {
                st.push(digest, RowState::Queued { size });
                st.redraw();
            }
            PullEvent::AlreadyExists { digest } => {
                st.push(digest, RowState::Exists);
                st.redraw();
            }
            PullEvent::Done { digest } => {
                st.set(digest, RowState::Done);
                st.redraw();
            }
            PullEvent::Downloading { .. } | PullEvent::Uploading { .. } => {
                let (digest, done, total, upload) = match ev {
                    PullEvent::Uploading {
                        digest,
                        done,
                        total,
                    } => (digest, done, Some(total), true),
                    PullEvent::Downloading {
                        digest,
                        done,
                        total,
                    } => (digest, done, total, false),
                    _ => return,
                };
                st.set(digest, RowState::Downloading { done, total });
                st.mark_upload(digest, upload);
                let due = st
                    .last_draw
                    .map(|t| t.elapsed() >= PULL_REDRAW_EVERY)
                    .unwrap_or(true);
                if due {
                    st.redraw();
                }
            }
        }
    }

    /// Final redraw — every line settles on its terminal state and the block
    /// stays on screen, exactly like `docker pull`'s summary. Skipped when the
    /// screen already shows the final state (every `Done` draws at once): a
    /// line the engine logged under the finished block (`vm image push`'s
    /// «pushed: …») must not be climbed over by a repaint that would then
    /// leave the block's first row behind.
    pub fn finish(&self) {
        self.stop_ticker();
        let mut st = self.state.lock().unwrap();
        if st.dirty || st.drawn != st.rows.len() {
            st.redraw();
        }
    }

    /// The pull failed mid-flight: every layer not yet in a terminal state
    /// settles on a red ✗ before the error propagates. Without this, the
    /// block froze on whatever frame the failure interrupted — blue bars at
    /// 60% over an error message, each one LYING that work was still moving.
    pub fn abort(&self) {
        self.stop_ticker();
        let mut st = self.state.lock().unwrap();
        for row in &mut st.rows {
            if matches!(
                row.state,
                RowState::Queued { .. } | RowState::Downloading { .. }
            ) {
                row.state = RowState::Failed;
            }
        }
        st.redraw();
    }
}

impl PullState {
    fn push(&mut self, digest: &str, state: RowState) {
        let short: String = digest
            .trim_start_matches("sha256:")
            .chars()
            .take(12)
            .collect();
        self.index.insert(digest.to_string(), self.rows.len());
        self.rows.push(PullRow {
            short,
            state,
            last_done: 0,
            last_advance: std::time::Instant::now(),
            upload: false,
        });
        self.dirty = true;
    }

    fn mark_upload(&mut self, digest: &str, upload: bool) {
        if let Some(&i) = self.index.get(digest) {
            self.rows[i].upload |= upload;
        }
    }

    fn set(&mut self, digest: &str, state: RowState) {
        if let Some(&i) = self.index.get(digest) {
            let row = &mut self.rows[i];
            if let RowState::Downloading { done, .. } = state {
                if done > row.last_done {
                    row.last_done = done;
                    row.last_advance = std::time::Instant::now();
                }
            }
            row.state = state;
            self.dirty = true;
        }
    }

    fn redraw(&mut self) {
        if !color_enabled() {
            return;
        }
        // One write for the whole block: cursor up over what is on screen,
        // then every line cleared and rewritten. Building the string first
        // and printing once keeps a parallel tick from tearing the frame.
        let mut out = String::new();
        if self.drawn > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn));
        }
        let budget = line_budget();
        for row in &self.rows {
            out.push_str("\r\x1b[K");
            out.push_str(&fit_width(&row.render(), budget));
            out.push('\n');
        }
        eprint!("{out}");
        use std::io::Write;
        let _ = std::io::stderr().flush();
        self.drawn = self.rows.len();
        self.last_draw = Some(std::time::Instant::now());
        self.dirty = false;
    }
}

impl PullRow {
    /// One layer's line. Terminal states are dimmed so the eye lands on what
    /// is still moving — with the ✔ in green (done) and the ✗ in red (failed)
    /// so the OUTCOME survives the dimming; the bar matches
    /// [`progress_bar`]'s glyphs and is blue while bytes flow, orange once
    /// they have sat still for [`PULL_STALL_AFTER`].
    fn render(&self) -> String {
        const WIDTH: usize = 20;
        const SPINNERS: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let short = &self.short;
        match &self.state {
            RowState::Queued { size } => format!(
                "\x1b[2m{short}  {} ({})\x1b[0m",
                super::po::t("waiting"),
                fmt_size(*size)
            ),
            RowState::Exists => format!(
                "\x1b[2m{short}\x1b[0m  {}✔\x1b[0m \x1b[2m{}\x1b[0m",
                color::GREEN,
                super::po::t("already exists")
            ),
            RowState::Done => format!(
                "\x1b[2m{short}\x1b[0m  {}✔\x1b[0m \x1b[2m{}\x1b[0m",
                color::GREEN,
                super::po::t(if self.upload {
                    "push complete"
                } else {
                    "download complete"
                })
            ),
            RowState::Failed => {
                format!("{short}  {}✗ {}\x1b[0m", color::RED, super::po::t("failed"))
            }
            RowState::Downloading { done, total } => {
                let spinner = SPINNERS[((done / (1024 * 1024)) as usize) % SPINNERS.len()];
                let tint = if self.last_advance.elapsed() >= PULL_STALL_AFTER {
                    color::ORANGE
                } else {
                    color::BLUE
                };
                match total {
                    Some(t) if *t > 0 => {
                        let frac = (*done as f64 / *t as f64).clamp(0.0, 1.0);
                        let filled = (frac * WIDTH as f64).round() as usize;
                        let bar: String = "█".repeat(filled) + &"░".repeat(WIDTH - filled);
                        format!(
                            "{short}  {tint}{spinner} {bar}\x1b[0m  {:>3}%  {} / {}",
                            (frac * 100.0) as u32,
                            fmt_size(*done),
                            fmt_size(*t)
                        )
                    }
                    _ => format!("{short}  {tint}{spinner}\x1b[0m {}", fmt_size(*done)),
                }
            }
        }
    }
}

pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut unit = 0;
    while val >= 1024.0 && unit < UNITS.len() - 1 {
        val /= 1024.0;
        unit += 1;
    }
    // 2 decimals for GiB+, 1 for KiB/MiB — readable without noise.
    let prec = if unit >= 3 { 2 } else { 1 };
    format!("{val:.prec$} {}", UNITS[unit])
}

/// Formats a unix instant (seconds) as LOCAL date/time "YYYY-MM-DD HH:MM".
/// Uses `localtime_r` (honors `/etc/localtime`/`TZ`); on failure, falls back to
/// the raw value.
pub fn fmt_local(unix: u64) -> String {
    let t = unix as libc::time_t;
    // SAFETY: `libc::tm` is a plain C struct of integers (and one pointer, which may be null);
    // all-zero bytes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is valid; `localtime_r` writes into `tm` (our buffer, of the
    // right size) and returns NULL only on error — which we handle below.
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if !ok {
        return unix.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

pub use delonix_node::now_unix;

/// Relative age in `docker ps` style — "About a minute ago", "3 hours ago".
/// Pure function on `secs` so it's testable without a clock.
pub fn fmt_age_secs(secs: u64) -> String {
    let d = fmt_duration_secs(secs);
    format!("{d} ago")
}

/// Human-readable duration, docker style: "5 seconds", "About a minute",
/// "2 hours". Deliberately coarse — in a table, "3 days" is more useful than
/// "3d 4h 12m".
///
/// Ports docker's `units.HumanDuration` to the letter, including the bucket
/// choice that at first glance looks arbitrary: days go up to **2 weeks**
/// (not 1), weeks up to **2 months**, months up to **2 years**. That is what
/// avoids the false plural — no bucket can yield "1 weeks"/"1 months", because
/// each one starts at 2. The first attempt here used the "obvious" limits
/// (1 week, 1 month) plus "About a month/year" to cover the singular, and it
/// actually printed "1 weeks" for everything between 7 and 13 days.
pub fn fmt_duration_secs(secs: u64) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    match secs {
        s if s < 1 => "Less than a second".to_string(),
        1 => "1 second".to_string(),
        s if s < MIN => format!("{s} seconds"),
        s if s < 2 * MIN => "About a minute".to_string(),
        s if s < HOUR => format!("{} minutes", s / MIN),
        s if s < 2 * HOUR => "About an hour".to_string(),
        s if s < 48 * HOUR => format!("{} hours", s / HOUR),
        s if s < 14 * DAY => format!("{} days", s / DAY),
        s if s < 60 * DAY => format!("{} weeks", s / (7 * DAY)),
        s if s < 730 * DAY => format!("{} months", s / (30 * DAY)),
        s => format!("{} years", s / (365 * DAY)),
    }
}

/// Age from a unix instant, tolerant of clocks that moved backwards (a
/// `created_unix` in the future yields 0, not a giant underflow).
pub fn fmt_age(created_unix: u64) -> String {
    fmt_age_secs(now_unix().saturating_sub(created_unix))
}

/// Boot instant (unix, seconds), from the `btime` field of `/proc/stat`.
fn boot_unix() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
}

/// How many seconds ago the container's init process started, from
/// `pid_starttime` (jiffies since boot, field 22 of `/proc/<pid>/stat`).
///
/// **Why not use `created_unix`**: the `Up …` of `docker ps` is the time since
/// STARTUP, not since creation. A container created yesterday and restarted 5
/// minutes ago (`container start`, `--restart` policy) would show "Up 1 day" —
/// false, and false precisely when it matters (debugging a crash-loop). The
/// process `starttime` is the only source that doesn't lie.
pub fn uptime_from_starttime(starttime_jiffies: u64) -> Option<u64> {
    // SAFETY: `sysconf` is thread-safe and has no effects; returns -1 on error.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 {
        return None;
    }
    let started_unix = boot_unix()? + starttime_jiffies / hz as u64;
    Some(now_unix().saturating_sub(started_unix))
}

/// The layers of a `stack apply`, rendered the way a CI renders a job: one line
/// per layer, in dependency order, each ticked with how long it took.
///
/// Why not the animated [`Progress`]: every layer prints its OWN per-resource
/// lines (`container/web: created`), which are the record of what happened. A
/// spinner rewriting its row would fight them for the same terminal line, and
/// folding them away would hide the one part worth keeping. The spinner belongs
/// where a step is silent for seconds (`vm image build`, `vm create`); a layer that
/// narrates itself needs grouping and timing, not animation.
///
/// A layer with nothing to do says so instead of claiming a tick it did not
/// earn — «0 resources» is information, and a green ✓ over no work is the kind
/// of quiet lie this engine keeps removing.
/// Announces one labelled unit of work, runs it, and closes it with the time it
/// took — `✗` on failure, so the error is attributed to the unit that produced
/// it rather than to the run as a whole.
///
/// **No spinner, and that is the whole difference from [`Progress`].** This is
/// for work that prints its OWN lines: a per-resource record (`container/web:
/// created`), or a nested `Progress` of its own. An animation rewriting its line
/// would fight them for the same row, and folding them away would hide the one
/// part worth keeping. `Progress` is for the opposite case — a step that is
/// SILENT for seconds, where the line it draws is the only thing there is.
///
/// The two callers are `Layers::run` (one Kind of a `stack apply`) and
/// `pod create` (one member). They share this instead of each printing its own
/// pair, because a `•` that a later `✓` has to match is exactly the kind of
/// agreement that drifts when it is written twice.
pub fn announced<T, F>(label: &str, icon: &str, f: F) -> delonix_model::Result<T>
where
    F: FnOnce() -> delonix_model::Result<T>,
{
    eprintln!(" {} {label} {icon}", paint(color::YELLOW, "•"));
    let t0 = std::time::Instant::now();
    let r = f();
    let mark = if r.is_ok() {
        paint(color::GREEN, "✓")
    } else {
        paint(color::RED, "✗")
    };
    eprintln!(" {mark} {label} {icon} {}", dim(&fmt_elapsed(t0.elapsed())));
    r
}

pub struct Layers {
    counts: std::collections::BTreeMap<String, usize>,
    started: std::time::Instant,
    ran: usize,
}

impl Layers {
    pub fn new(counts: std::collections::BTreeMap<String, usize>) -> Self {
        Self {
            counts,
            started: std::time::Instant::now(),
            ran: 0,
        }
    }

    /// Runs one layer, announcing it before and ticking it after. The closure is
    /// the Kind's own `apply`; its error passes straight through, with the layer
    /// closed as ✗ first so the failure is attributed to the layer that produced
    /// it rather than to the apply as a whole.
    pub fn run<F>(&mut self, kind: &str, icon: &str, f: F) -> delonix_model::Result<()>
    where
        F: FnOnce() -> delonix_model::Result<()>,
    {
        let n = self.counts.get(kind).copied().unwrap_or(0);
        // `Ingress` folds into `HTTPRoute` at load, so both count toward that layer.
        let n = if kind == k::HTTP_ROUTE {
            n + self.counts.get(k::INGRESS).copied().unwrap_or(0)
        } else {
            n
        };
        if n == 0 {
            return f(); // nothing declared: no line, no tick, no noise
        }
        self.ran += 1;
        // The journal (ADR-0069 item 4): one line before the layer runs and one
        // after, in the node's event log. A killed apply leaves `apply-started`
        // with no closing line, which is the answer to «how far did it get».
        let root = super::util::state_root();
        let detail = format!("{n} document(s)");
        delonix_node::events::emit(&root, "stack", "apply-started", kind, kind, Some(&detail));
        let result = announced(&format!("{kind} ({n})"), icon, f);
        match &result {
            Ok(()) => {
                delonix_node::events::emit(&root, "stack", "apply-done", kind, kind, Some(&detail))
            }
            Err(e) => delonix_node::events::emit(
                &root,
                "stack",
                "apply-failed",
                kind,
                kind,
                Some(&e.to_string()),
            ),
        }
        result
    }

    /// The total, once every layer has run.
    pub fn done(&self) {
        if self.ran == 0 {
            return;
        }
        eprintln!(
            "{}",
            dim(&super::po::tf(
                "{n} layer(s) in {t}",
                &[
                    ("n", &self.ran.to_string()),
                    ("t", &fmt_elapsed(self.started.elapsed())),
                ],
            ))
        );
    }
}

/// `kind`-style progress, with an **animated spinner**: each step shows a
/// spinning braille (` ⠋ Starting the control-plane 🕹️ `) on a background
/// thread, and the line is rewritten with ` ✓ …` (or ` ✗ …`) when it closes.
///
/// # Why a thread
///
/// The step's work (`node_exec_capture`) blocks the main thread, sometimes for
/// minutes (`kubeadm init` pulls images). Without a thread animating, the line
/// stayed frozen and looked hung. The thread only touches stderr (the step's
/// output goes to a captured file, see `node_exec_capture`), so there are never
/// two writes competing for the same line.
///
/// **Without a TTY (pipe, CI, `2>&1 | tee`)** there is no spinner and no `\r`:
/// only the final line is printed, one per step — which is what a CI log wants.
pub struct Progress {
    tty: bool,
    msg: String,
    /// The text the spinner thread draws, shared so [`retitle`](Self::retitle)
    /// can change it while the step stays open.
    live_msg: std::sync::Arc<std::sync::Mutex<String>>,
    icon: String,
    spin: Option<SpinnerHandle>,
    started: std::time::Instant,
    verbose: bool,
    /// A step shorter than this prints NOTHING — see `step_after`.
    threshold: std::time::Duration,
}

/// Output of the tools a step runs, held back while the step is running.
///
/// A CI log reads as one line per step because the hundreds of lines each step
/// produces are behind a fold — the answer to "what is it doing, and did it
/// work" is not in them, right up until the step fails, when it is *only* in
/// them. This is that fold: [`capture_line`] diverts a tool's output here, and
/// the step decides whether anyone ever sees it.
///
/// Bounded on purpose: a runaway tool must not turn a progress display into a
/// memory leak, and the tail is the part that explains a failure anyway.
static CAPTURE: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);
const CAPTURE_MAX: usize = 500;

/// Offers a line to the fold. `true` when it was taken (the caller must not
/// print it), `false` when no step is collecting and the caller owns it —
/// which is what keeps every command that does NOT use `Progress` printing
/// exactly as it did before.
pub fn capture_line(s: &str) -> bool {
    let mut g = match CAPTURE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    match g.as_mut() {
        Some(v) => {
            if v.len() == CAPTURE_MAX {
                v.remove(0);
            }
            v.push(s.to_string());
            true
        }
        None => false,
    }
}

fn capture_start() {
    let mut g = match CAPTURE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    *g = Some(Vec::new());
}

fn capture_take() -> Vec<String> {
    let mut g = match CAPTURE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    g.take().unwrap_or_default()
}

/// `DELONIX_VERBOSE` is set (and not `0`): stream everything instead of
/// folding it, and list what a summary line would otherwise count.
pub fn is_verbose() -> bool {
    std::env::var("DELONIX_VERBOSE").is_ok_and(|v| v != "0")
}

/// A step that already finished, printed as its closing line only:
/// ` ✓ <label> <icon> <time>`, the same shape [`Progress`] closes with.
///
/// For work too short to animate whose result is a COUNT, such as the files
/// a template writes. A spinner there would flash for a third of a second.
/// Listing every file was the alternative, and it buried the next phases
/// under seventy lines.
pub fn done_line(label: &str, icon: &str, took: std::time::Duration) {
    let icon = if icon.is_empty() {
        String::new()
    } else {
        format!(" {icon}")
    };
    eprintln!(
        " {} {label}{icon} {}",
        paint(color::GREEN, "✓"),
        dim(&fmt_elapsed(took))
    );
}

/// What a sweep did, the way an operator reads it: one aligned line per kind
/// of thing that went, every kind with nothing folded into a single quiet
/// line, and the space freed as the last line, the number that was asked for.
///
/// It replaces the one-line `removed: 2 container(s), 24 orphan dir(s), 0
/// image(s), 0 blob(s) …` that `system prune` printed: nine counters, most of
/// them zero, every noun with a `(s)`. The count sits in its own column, so a
/// label never needs a plural.
pub struct Tally {
    mark: &'static str,
    rows: Vec<(String, u64)>,
}

impl Tally {
    /// A tally of work done (`✓`).
    pub fn done() -> Self {
        Self {
            mark: "✓",
            rows: Vec::new(),
        }
    }

    /// A tally of work a dry run would do (`·`).
    pub fn planned() -> Self {
        Self {
            mark: "·",
            rows: Vec::new(),
        }
    }

    /// Counts `n` of `label`, a noun phrase already translated
    /// (`orphan directories`).
    pub fn add(&mut self, label: &str, n: u64) -> &mut Self {
        self.rows.push((label.to_string(), n));
        self
    }

    /// Did anything count?
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|(_, n)| *n == 0)
    }

    /// The lines, without colour: the shape the tests pin.
    #[cfg(test)]
    pub fn lines(&self) -> Vec<String> {
        self.render(false)
    }

    fn render(&self, colour: bool) -> Vec<String> {
        let paint_if = |c: &str, s: &str| {
            if colour {
                paint(c, s)
            } else {
                s.to_string()
            }
        };
        let some: Vec<&(String, u64)> = self.rows.iter().filter(|(_, n)| *n > 0).collect();
        let none: Vec<&str> = self
            .rows
            .iter()
            .filter(|(_, n)| *n == 0)
            .map(|(l, _)| l.as_str())
            .collect();
        let label_w = some
            .iter()
            .map(|(l, _)| l.chars().count())
            .max()
            .unwrap_or(0);
        let count_w = some
            .iter()
            .map(|(_, n)| n.to_string().len())
            .max()
            .unwrap_or(0);
        let mut out: Vec<String> = some
            .iter()
            .map(|(l, n)| {
                let pad = label_w - l.chars().count();
                format!(
                    " {} {l}{}  {n:>count_w$}",
                    paint_if(color::GREEN, self.mark),
                    " ".repeat(pad)
                )
            })
            .collect();
        if !none.is_empty() && !some.is_empty() {
            out.push(paint_if(
                color::GRAY,
                &format!(
                    "   {}",
                    super::po::tf("nothing in: {kinds}", &[("kinds", &none.join(", "))])
                ),
            ));
        }
        out
    }

    pub fn print(&self) {
        for l in self.render(color_enabled()) {
            println!("{l}");
        }
    }
}

/// `1.2s` / `1m03s` — the shape a CI step timer has.
pub fn fmt_elapsed(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

struct SpinnerHandle {
    stop: std::sync::Arc<Gate>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// An INTERRUPTIBLE gate for the spinner's threshold wait.
///
/// A step that finishes faster than its threshold must close in microseconds,
/// not at the next poll boundary. `close_line` joins the spinner thread, and the
/// old `sleep`-in-20 ms-slices left up to one slice of latency on EVERY `run`,
/// even when the step is far under the threshold and nothing is ever drawn —
/// measured (ADR-0095) as ~20 ms, the WHOLE of a host `container run`'s
/// `pre_spawn`, a cost that is pure chrome and should not exist. A condvar lets
/// [`signal`](Gate::signal) wake the waiter the instant the work finishes, so a
/// fast step closes immediately and a slow one still announces itself after the
/// threshold exactly as before (output unchanged — only the dead wait is gone).
struct Gate {
    stopped: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            stopped: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    /// The step closed: wake the waiter at once.
    fn signal(&self) {
        if let Ok(mut g) = self.stopped.lock() {
            *g = true;
        }
        self.cv.notify_all();
    }

    /// Has the step closed? Read by the TTY frame loop between frames.
    fn is_stopped(&self) -> bool {
        self.stopped.lock().map(|g| *g).unwrap_or(true)
    }

    /// Wait `quiet_for` out, giving up the instant [`signal`](Gate::signal) fires.
    /// `true` = the work proved slow enough to be worth drawing; `false` = it
    /// closed first. Shared by BOTH ways a step announces itself — the spinner on
    /// a TTY and the single line off one — so the threshold rule stays identical.
    fn wait_out(&self, quiet_for: std::time::Duration) -> bool {
        let guard = match self.stopped.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let (_guard, timeout) = self
            .cv
            .wait_timeout_while(guard, quiet_for, |stopped| !*stopped)
            .unwrap_or_else(|p| p.into_inner());
        // Timed out WITHOUT being signalled ⇒ the work is slow enough to draw.
        timeout.timed_out()
    }
}

/// Spinner frames (braille, like `kind`/`spinnies`).
const SPIN_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

impl Progress {
    pub fn new() -> Self {
        // SAFETY: isatty has no preconditions; 2 = stderr.
        let tty = unsafe { libc::isatty(2) } == 1;
        Self {
            tty,
            msg: String::new(),
            live_msg: std::sync::Arc::new(std::sync::Mutex::new(String::new())),
            icon: String::new(),
            spin: None,
            started: std::time::Instant::now(),
            threshold: std::time::Duration::ZERO,
            // The escape hatch out of the fold, for the run where the collapsed
            // line is exactly what you do not want. Also honoured by `--verbose`
            // where the command has one.
            verbose: is_verbose(),
        }
    }

    /// Streams every step's output instead of folding it away.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = self.verbose || verbose;
        self
    }

    /// Does a step draw ONE line that rewrites itself (a TTY, not verbose)?
    /// Off a TTY, or verbose, every step prints its own lines and the output of
    /// the tools streams through. A caller that groups many steps under one
    /// line ([`retitle`](Self::retitle)) only does so when this is true.
    pub fn live(&self) -> bool {
        self.tty && !self.verbose
    }

    /// Renames the OPEN step without closing it: the spinner draws the new text
    /// from its next frame, and the closing line carries it. The fold keeps
    /// collecting across the rename, so a failure shows the tail of everything
    /// the step ran, not only the last part.
    ///
    /// This is what lets one line stand for a whole stage of a build
    /// (`build [3/6] RUN cargo build…`) instead of one line per instruction.
    /// Off a live TTY nothing is printed here; there the caller opens a real
    /// step per item instead.
    pub fn retitle(&mut self, msg: &str) {
        self.msg = msg.to_string();
        if let Ok(mut g) = self.live_msg.lock() {
            *g = msg.to_string();
        }
    }

    /// Announces the whole plan up front, one `○` per step still to come.
    ///
    /// **What this adds is the answer to «how much is left».** A spinner says
    /// what is happening now and a closed line says what happened; neither says
    /// how far along you are, and on a `cluster kubeadm` — six to nine steps,
    /// several minutes each — that is the question being asked.
    ///
    /// Printed ONCE, and deliberately not redrawn. The alternative was to keep a
    /// live block and move the cursor up on every change, which looks better on
    /// a TTY and is worse everywhere else: this output goes to stderr, and
    /// stderr here lands in pipes, in `tee`, in CI logs and in `2>&1` files
    /// where cursor movement is garbage. The same reason `close_line` already
    /// branches on `tty`. So the reader gets the map first, then walks it — the
    /// steps close underneath, in order, exactly as before.
    ///
    /// Does nothing when the list is empty, so a caller that cannot enumerate
    /// its steps (the `build`, whose instruction count depends on a file it has
    /// not parsed yet) simply does not call it.
    pub fn plan(&mut self, steps: &[String]) {
        if steps.is_empty() {
            return;
        }
        for s in steps {
            eprintln!(" {} {}", dim("○"), dim(s));
        }
    }

    /// Like [`step`](Self::step), but SILENT while the work stays under `after`:
    /// no spinner, and no final line either.
    ///
    /// Measured, which is why it exists: `container run` with the image already
    /// in the store takes 0.43s end to end, so a spinner there is a flash of
    /// chrome over work nobody was waiting for. The same call on the FIRST run
    /// of an image extracts every layer (`ensure_layers`) with no output at all
    /// — tens of seconds of silence on a big image. One threshold covers both:
    /// nothing is drawn for the fast path, and the slow one animates.
    pub fn step_after(&mut self, msg: &str, icon: &str, after: std::time::Duration) {
        self.threshold = after;
        self.step(msg, icon);
    }

    /// Opens a step and starts the spinner (on a TTY). `icon` is the ending emoji.
    pub fn step(&mut self, msg: &str, icon: &str) {
        self.close_line('✗'); // closes a previous step left open
        self.msg = msg.to_string();
        if let Ok(mut g) = self.live_msg.lock() {
            *g = msg.to_string();
        }
        self.icon = icon.to_string();
        self.started = std::time::Instant::now();
        // Verbose keeps the tools' output on screen, and a spinner rewriting
        // its line underneath a stream of output produces neither.
        if !self.verbose {
            capture_start();
        }
        let stop = Gate::new();
        let (s2, msg, icon) = (stop.clone(), self.msg.clone(), self.icon.clone());
        let quiet_for = self.threshold;
        if !self.tty || self.verbose {
            // Without a spinner the step still has to ANNOUNCE itself, or a
            // minutes-long step is a silent terminal.
            //
            // With no threshold that is immediate, as it always was. With one,
            // the announcement WAITS it out exactly like the spinner does —
            // which this branch used to skip, printing the bullet at once while
            // `close_line` suppresses the closing line for anything faster than
            // the threshold, on the stated reasoning that «under the threshold
            // the step never announced itself». That is true on a TTY, where the
            // spinner thread waits the threshold out before drawing anything,
            // and false here.
            //
            // So off a TTY a fast step opened a line that nothing ever closed.
            // Measured on `container run` with the image already in the store:
            // one `•`, zero `✓` — in CI, in a pipe, in any redirect, which is
            // where a stale «in progress» is least likely to be noticed and most
            // likely to be read later. The fast path was meant to keep the
            // output it always had; instead it gained a line that never resolves.
            if quiet_for.is_zero() {
                eprintln!(" {} {msg} {icon}", paint(color::YELLOW, "•"));
                return;
            }
            let handle = std::thread::spawn(move || {
                if !s2.wait_out(quiet_for) {
                    return;
                }
                eprintln!(" {} {msg} {icon}", paint(color::YELLOW, "•"));
            });
            self.spin = Some(SpinnerHandle {
                stop,
                handle: Some(handle),
            });
            return;
        }
        let live = self.live_msg.clone();
        let handle = std::thread::spawn(move || {
            use std::io::Write;
            if !s2.wait_out(quiet_for) {
                return;
            }
            let mut i = 0usize;
            while !s2.is_stopped() {
                let msg = live
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| msg.clone());
                // `\x1b[K` clears to the end of the line (avoids leftovers from
                // a longer frame). No `\n` — the line is rewritten in-place.
                eprint!(
                    "\r {} {msg} {icon}\x1b[K",
                    paint(color::YELLOW, SPIN_FRAMES[i % SPIN_FRAMES.len()])
                );
                let _ = std::io::stderr().flush();
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(90));
            }
        });
        self.spin = Some(SpinnerHandle {
            stop,
            handle: Some(handle),
        });
    }

    /// Closes the current step with `✓`.
    pub fn ok(&mut self) {
        self.close_line('✓');
    }

    /// Closes the open step as FAILED: a red `✗` instead of the tick, and the
    /// step's folded output unfolded underneath it.
    ///
    /// `close_line` has handled `'✗'` since it was written — the colour and
    /// the unfold are both there — but nothing public ever reached it, so
    /// every caller that wanted to report a failure called `ok()` and printed
    /// a GREEN TICK over it. On a destructive command that is not cosmetic:
    /// `✓ Resetting host 'w1'` tells an operator that w1 is clean when the
    /// host was never even reached.
    pub fn fail(&mut self) {
        self.close_line('✗');
    }

    /// Stops the spinner (if any) and writes the final line with `mark`.
    /// Idempotent — called by `ok`, by the next `step` and by `Drop`.
    fn close_line(&mut self, mark: char) {
        let had_spinner = self.spin.is_some();
        if let Some(mut s) = self.spin.take() {
            s.stop.signal();
            if let Some(h) = s.handle.take() {
                let _ = h.join();
            }
        } else if self.msg.is_empty() {
            return; // nothing open
        }
        let folded = capture_take();
        let elapsed = self.started.elapsed();
        // Under the threshold the step never announced itself, so closing it
        // would print a tick for a line the reader never saw starting.
        if elapsed < self.threshold {
            self.threshold = std::time::Duration::ZERO;
            self.msg.clear();
            let _ = folded;
            return;
        }
        self.threshold = std::time::Duration::ZERO;
        let took = dim(&fmt_elapsed(elapsed));
        let mark_s = match mark {
            '✓' => paint(color::GREEN, "✓"),
            '✗' => paint(color::RED, "✗"),
            other => other.to_string(),
        };
        // The icon is OPTIONAL now that `build` opens one step per instruction:
        // `RUN apt-get …  1.0s` with two spaces in the middle reads as
        // misalignment, and a Dockerfile instruction has no emoji that describes
        // it better than the text itself does. A conditional `format!` instead of
        // a fixed space — the same care the `Table` already takes measuring its
        // columns by content rather than fixing them.
        let icon = if self.icon.is_empty() {
            String::new()
        } else {
            format!(" {}", self.icon)
        };
        if self.tty && !self.verbose {
            // `\r` + clear the spinner line, then the final line.
            eprintln!("\r {mark_s} {}{icon} {took}\x1b[K", self.msg);
        } else if !self.msg.is_empty() {
            eprintln!(" {mark_s} {}{icon} {took}", self.msg);
        }
        // A FAILED step always unfolds. Hiding the output of the one thing that
        // broke is the single case where the fold costs more than it saves —
        // and it is the case the reader is in when they care at all.
        if mark == '✗' && !folded.is_empty() {
            for l in &folded {
                eprintln!("   {}", dim(l));
            }
        }
        let _ = had_spinner;
        self.msg.clear();
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        // A step left open (error midway) closes with ✗ instead of leaving the
        // spinner hanging.
        self.close_line('✗');
    }
}

#[cfg(test)]
mod namespace_cell_tests {
    use super::{namespace_cell, Table};

    /// The rule the six listings share, pinned in one place.
    ///
    /// `default` unfiltered is a dash so the whole column can disappear; named
    /// explicitly it prints, because dropping it would remove the one thing
    /// `--namespace default` was run to see. An EMPTY namespace is `default` —
    /// records written before the field existed have it empty, and printing an
    /// empty cell would read as «this row has no namespace», which no workload
    /// ever has.
    #[test]
    fn default_hides_unless_it_was_asked_for() {
        assert_eq!(namespace_cell("default", false), "-");
        assert_eq!(namespace_cell("", false), "-");
        assert_eq!(namespace_cell("default", true), "default");
        assert_eq!(namespace_cell("", true), "default");
        assert_eq!(namespace_cell("inquilino-b", false), "inquilino-b");
        assert_eq!(namespace_cell("inquilino-b", true), "inquilino-b");
    }

    /// The two halves have to work TOGETHER: the cell makes the column droppable
    /// and `drop_uninformative` is what drops it. Testing either alone proves
    /// nothing about what an operator sees.
    #[test]
    fn a_node_with_no_namespaces_loses_the_column_entirely() {
        let mut t = Table::new(&["NAME", "NAMESPACE"]);
        for name in ["a", "b"] {
            t.row(vec![name.to_string(), namespace_cell("default", false)]);
        }
        let out = t.drop_uninformative().render_all();
        assert!(
            !out.contains("NAMESPACE"),
            "a column of dashes shows no boundary; got:\n{out}"
        );

        let mut t = Table::new(&["NAME", "NAMESPACE"]);
        t.row(vec!["a".to_string(), namespace_cell("default", false)]);
        t.row(vec!["b".to_string(), namespace_cell("inquilino-b", false)]);
        let out = t.drop_uninformative().render_all();
        assert!(
            out.contains("NAMESPACE") && out.contains("inquilino-b"),
            "two namespaces IS the boundary worth showing; got:\n{out}"
        );
    }
}

#[cfg(test)]
mod tests {
    /// The kinds that went are aligned in two columns; the ones with nothing
    /// are one quiet line, never a row of zeros.
    #[test]
    fn a_tally_shows_what_went_and_folds_the_zeros() {
        let mut t = super::Tally::done();
        t.add("stopped containers", 2)
            .add("images", 0)
            .add("orphan directories", 24)
            .add("build cache entries", 0);
        assert_eq!(
            t.lines(),
            vec![
                format!(" ✓ stopped containers{}2", " ".repeat(3)),
                format!(" ✓ orphan directories{}24", " ".repeat(2)),
                format!("{}nothing in: images, build cache entries", " ".repeat(3)),
            ]
        );
        assert!(!t.is_empty());
    }

    /// With nothing at all there are no lines: the caller says so in its own
    /// words, rather than listing every kind as empty.
    #[test]
    fn an_empty_tally_prints_nothing() {
        let mut t = super::Tally::planned();
        t.add("images", 0).add("blobs", 0);
        assert!(t.lines().is_empty());
        assert!(t.is_empty());
    }

    /// A listing gets richer by ANSWERING more questions, not by carrying more
    /// columns: on a host with no passthrough and no cluster nodes, `GPU` and
    /// `ROLE` are two full columns of dashes, and the width they take is width the
    /// useful ones do not get.
    #[test]
    fn a_column_with_nothing_to_say_disappears_from_the_table() {
        let mut t = Table::new(&["NAME", "IMAGE", "ROLE", "GPU"]);
        t.row(vec!["a".into(), "alpine".into(), "-".into(), "-".into()]);
        t.row(vec!["b".into(), "debian".into(), "-".into(), "".into()]);
        let out = t.drop_uninformative().render_all();
        assert!(out.contains("IMAGE"), "{out}");
        assert!(
            !out.contains("ROLE"),
            "a column of only dashes stayed: {out}"
        );
        assert!(!out.contains("GPU"), "an empty column stayed: {out}");

        // A row that says something holds the whole column.
        let mut t = Table::new(&["NAME", "ROLE"]);
        t.row(vec!["a".into(), "-".into()]);
        t.row(vec!["b".into(), "worker".into()]);
        assert!(t.drop_uninformative().render_all().contains("ROLE"));
    }

    /// Two rules that keep it from surprising anyone: the identity never drops,
    /// and an EMPTY table drops nothing — with no rows there is no evidence a
    /// column is useless, and the header is the only thing an `ls` with no results
    /// has to say.
    #[test]
    fn the_first_column_and_an_empty_table_never_lose_columns() {
        let mut t = Table::new(&["NAME", "ROLE"]);
        t.row(vec!["-".into(), "-".into()]);
        let out = t.drop_uninformative().render_all();
        assert!(out.contains("NAME"), "the identity column dropped: {out}");

        let empty = Table::new(&["NAME", "ROLE", "GPU"]).drop_uninformative();
        let out = empty.render_all();
        for c in ["NAME", "ROLE", "GPU"] {
            assert!(
                out.contains(c),
                "{c} dropped on a table with no rows: {out}"
            );
        }
    }

    /// The right alignment is kept by INDEX, and dropping a column renumbers the
    /// ones that remain — without rewriting those indices the alignment silently
    /// shifts to the neighbouring column, the kind of defect you only see when the
    /// numbers go crooked in a wide table.
    #[test]
    fn dropping_a_column_does_not_shift_the_alignment_to_the_neighbour() {
        // VCPUS (idx 3) is the aligned one; IMAGE (idx 1) is going to drop.
        let mut t = Table::new(&["NAME", "IMAGE", "BACKEND", "VCPUS"]).right_align(3);
        t.row(vec!["a".into(), "-".into(), "libvirt".into(), "4".into()]);
        t.row(vec!["bb".into(), "-".into(), "libvirt".into(), "16".into()]);
        let t = t.drop_uninformative();
        assert_eq!(
            t.right,
            vec![2],
            "the index was not renumbered: {:?}",
            t.right
        );
        // And the visible effect: the numbers align to the right against each other.
        let out = t.render_all();
        assert!(out.contains(" 4") && out.contains("16"), "{out}");
    }

    use super::*;

    #[test]
    fn table_measures_by_the_widest_cell() {
        let mut t = Table::new(&["A", "B"]);
        t.row(vec!["um-nome-bem-comprido".into(), "x".into()]);
        t.row(vec!["curto".into(), "y".into()]);
        let w = t.widths();
        assert_eq!(w[0], "um-nome-bem-comprido".len());
        // A header wider than the content wins.
        assert_eq!(w[1], 1);
    }

    #[test]
    fn last_column_has_no_right_padding() {
        let mut t = Table::new(&["A", "B"]);
        t.row(vec!["a".into(), "b".into()]);
        let line = t.render(&t.rows[0], &t.widths());
        assert!(!line.ends_with(' '), "line with trailing spaces: {line:?}");
    }

    #[test]
    fn truncate_respects_the_maximum() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
        // Counts chars, not bytes — otherwise an accent would truncate too early.
        assert_eq!(truncate("ãããã", 4), "ãããã");
    }

    #[test]
    fn age_docker_style() {
        assert_eq!(fmt_age_secs(3), "3 seconds ago");
        assert_eq!(fmt_age_secs(90), "About a minute ago");
        assert_eq!(fmt_age_secs(600), "10 minutes ago");
        assert_eq!(fmt_age_secs(3 * 3600), "3 hours ago");
        assert_eq!(fmt_age_secs(5 * 86400), "5 days ago");
    }

    #[test]
    fn no_bucket_prints_a_false_plural() {
        // Regression: a real `image ls` showed "1 weeks ago" for a 7-day image.
        // No duration can produce "1 <plural>" — in docker the weeks/months/
        // years buckets all start at 2, by construction.
        const DAY: u64 = 86400;
        for s in [
            0u64,
            1,
            30,
            90,
            3600,
            5400,
            47 * 3600,
            7 * DAY,
            13 * DAY,
            14 * DAY,
            59 * DAY,
            60 * DAY,
            729 * DAY,
            730 * DAY,
            3650 * DAY,
        ] {
            let d = fmt_duration_secs(s);
            assert!(
                !d.starts_with("1 ") || d == "1 second",
                "false plural for {s}s: {d:?}"
            );
        }
        // And the bucket limits, to the letter of docker.
        assert_eq!(fmt_duration_secs(7 * DAY), "7 days");
        assert_eq!(fmt_duration_secs(13 * DAY), "13 days");
        assert_eq!(fmt_duration_secs(14 * DAY), "2 weeks");
        assert_eq!(fmt_duration_secs(60 * DAY), "2 months");
        assert_eq!(fmt_duration_secs(730 * DAY), "2 years");
    }

    #[test]
    fn age_with_a_clock_in_the_future_does_not_underflow() {
        // `created_unix` in the future (clock corrected backwards) used to give
        // a u64 underflow → "584 million years ago".
        let future = now_unix() + 3600;
        assert_eq!(fmt_age(future), "Less than a second ago");
    }

    #[test]
    fn locale_recognizes_pt_variants() {
        // The translation itself lives in the catalog (`cmd::po`); here it's
        // only the locale.
        set_lang("en");
        assert!(!is_pt());
        set_lang("pt");
        assert!(is_pt());
        // The pt locale and its regional spellings count as pt; anything else =
        // en (safe default).
        set_lang("pt_AO");
        assert!(is_pt());
        set_lang("fr");
        assert!(!is_pt());
        set_lang("en"); // reset so it doesn't affect other tests
    }

    #[test]
    fn readable_sizes() {
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1536), "1.5 KiB");
        assert_eq!(fmt_size(2 * 1024 * 1024 * 1024), "2.00 GiB");
    }

    #[test]
    fn display_ref_cuts_the_digest_when_there_is_a_tag() {
        // The case that motivated this: a kindest/node pinned by digest.
        assert_eq!(
            display_ref("kindest/node:v1.34.0@sha256:7416a61b42b1662ca6ca89f02028ac133a309a2a30ba309614e8ec94d976dc5a"),
            "kindest/node:v1.34.0"
        );
        assert_eq!(
            display_ref("nginx:latest@sha256:abcdef0123"),
            "nginx:latest"
        );
        // Without a digest, untouched.
        assert_eq!(display_ref("alpine:3.19"), "alpine:3.19");
        assert_eq!(display_ref("nginx"), "nginx");
    }

    #[test]
    fn display_ref_without_a_tag_shortens_the_digest_but_does_not_drop_it() {
        // `repo@sha256:…` — the digest is the ONLY identification; it's
        // shortened, not removed (otherwise two different images would end up
        // with the same name).
        assert_eq!(
            display_ref("myrepo@sha256:7416a61b42b1662ca6ca89f0"),
            "myrepo@sha256:7416a61b"
        );
    }

    #[test]
    fn display_ref_does_not_confuse_the_registry_port_with_a_tag() {
        // `reg:5000/img@sha256:…` — the `:5000` is the host port, NOT a tag.
        // The tag, if any, comes after the last '/'. Here there is none →
        // shorten the digest.
        assert_eq!(
            display_ref("reg:5000/img@sha256:7416a61b42b1662c"),
            "reg:5000/img@sha256:7416a61b"
        );
        // With a port AND a tag, the tag identifies → cut the digest.
        assert_eq!(
            display_ref("reg:5000/img:v2@sha256:7416a61b"),
            "reg:5000/img:v2"
        );
    }

    /// The pull block speaks in color: green ✔ for a finished layer, red ✗
    /// for one the abort settled, a blue bar while bytes flow and orange once
    /// they sat still past the stall threshold. Asserted on glyphs and ANSI
    /// codes only — the words next to them come from the po catalogue.
    #[test]
    fn pull_rows_carry_their_state_in_color() {
        let now = std::time::Instant::now();
        let row = |state| PullRow {
            short: "0123456789ab".into(),
            state,
            last_done: 0,
            last_advance: now,
            upload: false,
        };

        let out = row(RowState::Done).render();
        assert!(out.contains(color::GREEN) && out.contains('✔'), "{out}");
        let out = row(RowState::Exists).render();
        assert!(out.contains(color::GREEN) && out.contains('✔'), "{out}");
        let out = row(RowState::Failed).render();
        assert!(out.contains(color::RED) && out.contains('✗'), "{out}");

        let downloading = RowState::Downloading {
            done: 5,
            total: Some(10),
        };
        let out = row(downloading).render();
        assert!(out.contains(color::BLUE), "healthy must be blue: {out}");

        // A row whose bytes last moved two thresholds ago renders orange.
        // (`checked_sub` only fails within seconds of boot — skip then.)
        if let Some(past) = now.checked_sub(PULL_STALL_AFTER + PULL_STALL_AFTER) {
            let stalled = PullRow {
                short: "0123456789ab".into(),
                state: RowState::Downloading {
                    done: 5,
                    total: Some(10),
                },
                last_done: 5,
                last_advance: past,
                upload: false,
            };
            let out = stalled.render();
            assert!(out.contains(color::ORANGE), "stalled must be orange: {out}");
            assert!(!out.contains(color::BLUE), "{out}");
        }
    }

    /// `abort` settles every layer still queued or in flight on ✗ and leaves
    /// the finished ones alone — a failing pull must not freeze mid-bar,
    /// lying that work is still moving under the error message.
    #[test]
    fn abort_fails_unfinished_layers_only() {
        use delonix_oci::registry::PullEvent;
        let r = PullRenderer::new();
        r.handle(PullEvent::Queued {
            digest: "sha256:aaa",
            size: 10,
        });
        r.handle(PullEvent::Queued {
            digest: "sha256:bbb",
            size: 10,
        });
        r.handle(PullEvent::Downloading {
            digest: "sha256:bbb",
            done: 5,
            total: Some(10),
        });
        r.handle(PullEvent::Done {
            digest: "sha256:aaa",
        });
        r.abort();
        let st = r.state.lock().unwrap();
        assert!(matches!(st.rows[0].state, RowState::Done));
        assert!(matches!(st.rows[1].state, RowState::Failed));
    }

    /// No line of the block is ever wider than the columns it is given, in
    /// any state — the defect was a `vm image pull` line wider than the
    /// terminal, whose wrapped row every repaint left behind. A line that
    /// fits comes back unchanged; a cut one ends in `…` and a colour reset.
    #[test]
    fn a_pull_line_never_exceeds_the_given_columns() {
        let now = std::time::Instant::now();
        let states = || {
            vec![
                RowState::Queued { size: 180_355_072 },
                RowState::Exists,
                RowState::Done,
                RowState::Failed,
                RowState::Downloading {
                    done: 123_456_789,
                    total: Some(180_355_072),
                },
                RowState::Downloading {
                    done: 123_456_789,
                    total: None,
                },
            ]
        };
        for upload in [false, true] {
            for state in states() {
                let line = PullRow {
                    short: "0123456789ab".into(),
                    state,
                    last_done: 0,
                    last_advance: now,
                    upload,
                }
                .render();
                let full = visible_width(&line);
                for cols in 1..=120 {
                    let fit = fit_width(&line, cols);
                    let w = visible_width(&fit);
                    assert!(w <= cols, "{w} > {cols}: {fit:?}");
                    if full <= cols {
                        assert_eq!(fit, line, "a line that fits is left alone");
                    } else {
                        assert_eq!(w, cols, "a cut line uses the whole width");
                        assert!(fit.contains('…'), "{fit:?}");
                        // A colour opened before the cut is closed.
                        if fit.contains('\x1b') {
                            assert!(fit.ends_with("\x1b[0m"), "{fit:?}");
                        }
                    }
                }
            }
        }
        // The aggregate bar's label is the long part: a reference wider than
        // any terminal still fits after the cut.
        let long = format!("⠋ [vm pull] ghcr.io/{}:tag  ████  42%", "x".repeat(200));
        assert_eq!(visible_width(&fit_width(&long, 80)), 80);
        assert_eq!(fit_width("abc", 3), "abc");
        assert_eq!(fit_width("abcd", 3), "ab…");
        assert_eq!(fit_width("\x1b[2mabcd\x1b[0m", 3), "\x1b[2mab…\x1b[0m");
    }

    /// A layer the destination already holds is laid out as such — the green
    /// ✔ and «already exists», the line a container pull shows for a layer
    /// already in the CAS — and never turns into a bar.
    #[test]
    fn an_already_present_layer_renders_as_already_exists() {
        use delonix_oci::registry::PullEvent;
        let r = PullRenderer::new();
        r.handle(PullEvent::AlreadyExists {
            digest: "sha256:0123456789abcdef",
        });
        r.handle(PullEvent::Queued {
            digest: "sha256:fedcba9876543210",
            size: 10,
        });
        r.finish();
        let st = r.state.lock().unwrap();
        assert_eq!(st.rows.len(), 2, "one line per layer");
        assert!(matches!(st.rows[0].state, RowState::Exists));
        let out = st.rows[0].render();
        assert!(out.starts_with("\x1b[2m0123456789ab"), "{out}");
        assert!(out.contains('✔') && out.contains(color::GREEN), "{out}");
        assert!(out.contains(super::super::po::t("already exists")), "{out}");
        assert!(!out.contains('█') && !out.contains('░'), "{out}");
    }

    /// A push draws through the same block: its `Uploading` ticks move the
    /// layer's bar, and the layer settles on «push complete» — while a
    /// pulled layer still says «download complete».
    #[test]
    fn an_uploaded_layer_settles_on_push_complete() {
        use delonix_oci::registry::PullEvent;
        let r = PullRenderer::new();
        r.handle(PullEvent::Queued {
            digest: "sha256:up",
            size: 10,
        });
        r.handle(PullEvent::Queued {
            digest: "sha256:down",
            size: 10,
        });
        r.handle(PullEvent::Uploading {
            digest: "sha256:up",
            done: 4,
            total: 10,
        });
        {
            let st = r.state.lock().unwrap();
            assert!(matches!(
                st.rows[0].state,
                RowState::Downloading {
                    done: 4,
                    total: Some(10)
                }
            ));
            assert!(st.rows[0].render().contains(" 40%"));
        }
        r.handle(PullEvent::Downloading {
            digest: "sha256:down",
            done: 10,
            total: Some(10),
        });
        r.handle(PullEvent::Done {
            digest: "sha256:up",
        });
        r.handle(PullEvent::Done {
            digest: "sha256:down",
        });
        r.finish();
        let st = r.state.lock().unwrap();
        let (up, down) = (st.rows[0].render(), st.rows[1].render());
        assert!(up.contains(super::super::po::t("push complete")), "{up}");
        assert!(
            down.contains(super::super::po::t("download complete")),
            "{down}"
        );
    }
    #[test]
    fn a_key_that_fills_the_column_still_gets_a_space() {
        // `{k:<16}` pads UP TO 16 columns and never past them, so a key of 15
        // characters, and any longer one, welded itself to the value. Measured
        // on 2026-12-19 on `telemetry probe` against the local telemetry stack,
        // where the key is the exporter id:
        // `prometheus_remote_write/prometheus:1 record(s) left`. The literal key
        // `Default backend` was already affected in the shipped product.
        let mut d = Describe::new();
        d.field("Default backend", "nginx");
        d.field("prometheus_remote_write/prometheus", "1 record(s) left");
        for line in &d.lines {
            let (key, rest) = line.split_once(':').expect("a key and a value");
            assert!(
                rest.starts_with(' '),
                "'{key}:' welded itself to its value: {line}"
            );
        }
    }

    #[test]
    fn a_key_that_fits_keeps_the_column_it_always_had() {
        // The floor is all that changes. If a key that already fits moved, every
        // golden in the repo would move with it, and the fix would cost more
        // than the defect it corrects.
        let mut d = Describe::new();
        d.field("Canary", "c5b5c9fd7e58adc4");
        assert_eq!(d.lines[0], "Canary:         c5b5c9fd7e58adc4");
    }
}
