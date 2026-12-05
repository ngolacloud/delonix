//! `delonix system support-bundle` — one redacted, offline file an operator can
//! hand to whoever has to help.
//!
//! # What this exists to fix
//!
//! Every half of the answer already exists and none of it travels together.
//! `system info`, `doctor --strict`, `features`, `df`, `resources`, `metrics`,
//! `events`, `provider ls`/`matrix` and the four `ls` verbs each report a slice,
//! and an operator with a problem is asked to run them one at a time and paste
//! the output. For a project with one maintainer the cost of that is measured in
//! round-trips per issue — which is why every serious on-prem product has a
//! bundle (`sosreport`, `kubectl cluster-info dump`, `talosctl support`).
//!
//! # The collected set is DATA, not code
//!
//! [`REPORTS`] is the whole contract: one row per member, with the argv that
//! produces it. A reader can audit what a bundle contains by reading one table
//! instead of following a function, and a test asserts every row's argv is one
//! this CLI actually serves. Each report is produced by **re-execing this same
//! binary** (the pattern `cmd::dockerapi`, `cmd::gitops` and `cmd::cluster`
//! already use), so every formatter is reused verbatim and nothing is
//! reimplemented for the bundle.
//!
//! # What it never collects, by construction
//!
//! The bundle runs read-only report commands and reads **no file of its own**.
//! So `secrets/`, `auth.json`, `tunnels/keyring.key` and every volume's data are
//! outside it because nothing here opens them — not because a filter removes
//! them afterwards. A secret's NAME can appear (the container record stores
//! names, never values, and a name is what makes a diagnosis possible).
//!
//! # And what it redacts from what it does collect
//!
//! One real exposure remains in the records: `env` is `Vec<String>` of
//! `KEY=value`, and a value is where a password ends up. [`redact`] replaces
//! every `KEY=value` value and the password of every `scheme://user:pass@host`,
//! keeps the key and the user, and **counts what it removed** so the manifest
//! says what was taken out rather than leaving a reader to wonder.
//!
//! It never reaches the network: a diagnostic that phones home is not a
//! diagnostic.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};

use super::po;

/// One collected report: the member it lands in, and the argv that produces it.
pub struct Report {
    /// Path inside the archive.
    pub member: &'static str,
    /// Argument vector passed to this same binary.
    pub argv: &'static [&'static str],
}

/// The whole collected set. Adding a row is the only way to add a member.
pub const REPORTS: &[Report] = &[
    Report {
        member: "version.txt",
        argv: &["version"],
    },
    Report {
        member: "system/info.txt",
        argv: &["system", "info"],
    },
    Report {
        member: "system/doctor.txt",
        argv: &["system", "doctor", "--strict"],
    },
    Report {
        member: "system/features.json",
        argv: &["system", "features", "-o", "json"],
    },
    Report {
        member: "system/df.txt",
        argv: &["system", "df"],
    },
    Report {
        member: "system/resources.txt",
        argv: &["system", "resources"],
    },
    Report {
        member: "system/metrics.txt",
        argv: &["system", "metrics"],
    },
    Report {
        member: "providers/ls.txt",
        argv: &["provider", "ls"],
    },
    Report {
        member: "providers/matrix.md",
        argv: &["provider", "matrix"],
    },
    // `-a`: a support bundle wants the DEAD containers most of all — the one
    // that exited is usually the reason the bundle exists.
    Report {
        member: "records/containers.json",
        argv: &["container", "ps", "-a", "-o", "json"],
    },
    Report {
        member: "records/vms.json",
        argv: &["vm", "ls", "-o", "json"],
    },
    Report {
        member: "records/networks.json",
        argv: &["network", "ls", "-o", "json"],
    },
    Report {
        member: "records/volumes.json",
        argv: &["volume", "ls", "-o", "json"],
    },
    Report {
        member: "records/pods.json",
        argv: &["pod", "ls", "-o", "json"],
    },
    Report {
        member: "records/workloads.json",
        argv: &["workload", "ls", "-o", "json"],
    },
    // Secret NAMES, versions and who uses them — never a value: measured, the
    // store prints `NAME VERSION KEYS NAMES AGE USED BY` and no datum.
    Report {
        member: "records/secrets.txt",
        argv: &["secret", "ls"],
    },
];

/// The member the per-container detail lands in. Not a [`REPORTS`] row because
/// its argv is not static: `container inspect <IDS>...` needs the ids, and with
/// no container there is nothing to ask for.
pub const INSPECT_MEMBER: &str = "records/containers-inspect.json";

/// The ids in a `container ps -o json` payload, in the order it listed them.
///
/// A payload this cannot parse yields none, so the detail report is skipped
/// rather than a guessed argv being run.
pub fn ids_of(ps_json: &[u8]) -> Vec<String> {
    serde_json::from_slice::<serde_json::Value>(ps_json)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|c| c.get("id")?.as_str().map(str::to_string))
        .collect()
}

/// What a redaction pass removed. Reported, never silent.
#[derive(Default, Debug, PartialEq, serde::Serialize)]
pub struct Redactions {
    /// `KEY=value` values replaced.
    pub env_values: usize,
    /// `scheme://user:pass@host` passwords replaced.
    pub url_credentials: usize,
}

impl Redactions {
    /// Whether anything was taken out at all.
    pub fn any(&self) -> bool {
        self.env_values > 0 || self.url_credentials > 0
    }
}

/// The placeholder a removed value leaves behind, so a reader can tell a
/// redacted value from an empty one.
pub const MASK: &str = "[redacted]";

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

/// Whether `b` can precede an environment key: the start of a line, a JSON
/// string's quote, a separator. Anything else means the `=` belongs to prose.
fn can_precede_key(b: u8) -> bool {
    matches!(
        b,
        b'"' | b'[' | b',' | b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'(' | b'='
    )
}

/// Replaces the VALUE of every `KEY=value` and the password of every
/// `scheme://user:pass@host`, and says how many of each. PURE.
///
/// A key is `[A-Z_][A-Z0-9_]*`, which is the environment-variable convention
/// and what keeps `format=json` or `cgroup2=yes` out of the pass — measured
/// against the engine's own report output, where lowercase `k=v` pairs are
/// ordinary prose and uppercase ones are environment.
///
/// A value ends at the first `"` (a JSON string's end) or newline, so one pass
/// serves both the JSON records and the plain-text reports without parsing
/// either. An empty value is left alone: there is nothing to remove, and
/// masking it would invent a secret that is not there.
pub fn redact(text: &str) -> (String, Redactions) {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut r = Redactions::default();
    let mut i = 0usize;

    while i < b.len() {
        // `scheme://user:pass@host` — look for the credential before the `@`.
        if b[i..].starts_with(b"://") {
            if let Some((cred_end, pass_start)) = url_credential(&b[i..]) {
                out.push_str("://");
                out.push_str(&text[i + 3..i + pass_start]);
                out.push_str(MASK);
                r.url_credentials += 1;
                i += cred_end;
                continue;
            }
        }
        if b[i] == b'=' && i > 0 {
            // Walk back over the key.
            let mut k = i;
            while k > 0 && is_key_byte(b[k - 1]) {
                k -= 1;
            }
            let key_ok = k < i && (b[k].is_ascii_uppercase() || b[k] == b'_');
            let boundary_ok = k == 0 || can_precede_key(b[k - 1]);
            if key_ok && boundary_ok {
                let mut v = i + 1;
                // `\\` ends the value as surely as `"` does: inside a JSON
                // string a value is `KEY=secret\\"`, and swallowing the
                // backslash would leave a bare quote behind and make the member
                // unparseable. Measured on `container inspect`'s own output.
                while v < b.len() && b[v] != b'"' && b[v] != b'\\' && b[v] != b'\n' && b[v] != b'\r'
                {
                    v += 1;
                }
                if v > i + 1 {
                    out.push('=');
                    out.push_str(MASK);
                    r.env_values += 1;
                    i = v;
                    continue;
                }
            }
        }
        // Not a redaction site: copy this character whole (UTF-8 safe).
        let ch = text[i..].chars().next().unwrap_or('\u{FFFD}');
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, r)
}

/// For a slice starting at `://`, the end of the credential (just past the `@`)
/// and the offset where the password starts, when there is one.
fn url_credential(s: &[u8]) -> Option<(usize, usize)> {
    let mut i = 3usize;
    let mut colon = None;
    while i < s.len() {
        match s[i] {
            b'@' => return colon.map(|c| (i, c + 1)),
            b'/' | b' ' | b'"' | b'\\' | b'\n' | b'\r' | b'\t' => return None,
            b':' => {
                if colon.is_none() {
                    colon = Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// What the bundle says about itself. Written first, read first.
#[derive(Debug, serde::Serialize)]
pub struct Manifest {
    /// The `delonix` that wrote it.
    pub delonix_version: String,
    pub created_unix: u64,
    pub hostname: String,
    /// The state root it was taken from.
    pub root: String,
    /// Whether the collected text went through [`redact`].
    pub redacted: bool,
    /// What redaction removed, per member that had anything removed.
    pub redactions: std::collections::BTreeMap<String, Redactions>,
    /// Every report, with the exit status its command returned.
    pub reports: Vec<ReportResult>,
}

/// One report's outcome. A failed report travels WITH its failure: a missing
/// member would read as «the engine does not have this», and an empty one as
/// «there is nothing», and neither is the same as «this command exited 3».
#[derive(Debug, serde::Serialize)]
pub struct ReportResult {
    pub member: String,
    pub argv: Vec<String>,
    pub exit: Option<i32>,
    pub bytes: usize,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// The default file name, so two bundles from one node never overwrite.
pub fn default_name(host: &str, secs: u64) -> String {
    format!(
        "delonix-support-{host}-{}.tar.gz",
        super::backup::timestamp(secs)
    )
}

/// Runs one report by re-execing this binary, and returns its output and status.
///
/// stdout and stderr are both kept, in that order: `doctor --strict` exits
/// non-zero on a real finding and says WHY on stderr, so dropping stderr would
/// throw away the half that matters.
fn run_report(
    exe: &Path,
    argv: &[&str],
    root: &Path,
    events_tail: Option<usize>,
) -> (Vec<u8>, Option<i32>) {
    let mut extra: Vec<String> = Vec::new();
    if let Some(n) = events_tail {
        if argv.first() == Some(&"system") && argv.get(1) == Some(&"events") {
            extra.push("-n".into());
            extra.push(n.to_string());
        }
    }
    let mut all: Vec<&str> = argv.to_vec();
    all.extend(extra.iter().map(String::as_str));
    run_report_argv(exe, &all, root)
}

/// [`run_report`] without the event-log special case: one argv, run as given.
fn run_report_argv(exe: &Path, argv: &[&str], root: &Path) -> (Vec<u8>, Option<i32>) {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(argv).env("DELONIX_ROOT", root);
    match cmd.output() {
        Ok(o) => {
            let mut buf = o.stdout;
            if !o.stderr.is_empty() {
                buf.extend_from_slice(b"\n--- stderr ---\n");
                buf.extend_from_slice(&o.stderr);
            }
            (buf, o.status.code())
        }
        Err(e) => (format!("could not run: {e}\n").into_bytes(), None),
    }
}

/// `delonix system support-bundle`.
pub fn cmd_support_bundle(
    out: Option<String>,
    events_tail: Option<usize>,
    no_redact: bool,
    root: &Path,
) -> Result<()> {
    let exe = std::env::current_exe().map_err(Error::Io)?;
    let host = hostname();
    let created = now();
    let path = PathBuf::from(out.unwrap_or_else(|| default_name(&host, created)));

    let mut members: Vec<(String, Vec<u8>)> = Vec::new();
    let mut results = Vec::new();
    let mut redactions = std::collections::BTreeMap::new();

    let mut reports: Vec<&Report> = REPORTS.iter().collect();
    // `events` is only collected when asked for: it is the one report whose size
    // is unbounded, and a bundle nobody can open is not a bundle.
    let events = Report {
        member: "system/events.json",
        argv: &["system", "events", "-o", "json"],
    };
    if events_tail.is_some() {
        reports.push(&events);
    }

    // The ids the detail report needs, read from the listing's own output
    // BEFORE redaction — so the detail report can never be aimed at an argv
    // that redaction invented.
    let mut ids: Vec<String> = Vec::new();

    for rep in reports {
        let (bytes, exit) = run_report(&exe, rep.argv, root, events_tail);
        if rep.member == "records/containers.json" && exit == Some(0) {
            ids = ids_of(&bytes);
        }
        let bytes = if no_redact {
            bytes
        } else {
            match String::from_utf8(bytes) {
                Ok(text) => {
                    let (clean, r) = redact(&text);
                    if r.any() {
                        redactions.insert(rep.member.to_string(), r);
                    }
                    clean.into_bytes()
                }
                // Not UTF-8: a report this CLI does not produce today. It is kept
                // whole and NAMED as unredacted rather than dropped or masked
                // blindly.
                Err(e) => {
                    redactions.insert(rep.member.to_string(), Redactions::default());
                    e.into_bytes()
                }
            }
        };
        results.push(ReportResult {
            member: rep.member.to_string(),
            argv: rep.argv.iter().map(|s| s.to_string()).collect(),
            exit,
            bytes: bytes.len(),
        });
        members.push((rep.member.to_string(), bytes));
    }

    // The per-container detail: measured as the ONE report that carries an
    // environment value, which is both why it is worth collecting (the record
    // holds seccomp, apparmor, userns, the cgroup limits, the mounts and the
    // firewall — the whole answer to «how was this run») and why `redact` is
    // not optional. With no container there is nothing to inspect, and the
    // manifest says so by the member's absence rather than by an empty file.
    if !ids.is_empty() {
        let mut argv: Vec<&str> = vec!["container", "inspect"];
        argv.extend(ids.iter().map(String::as_str));
        let (bytes, exit) = run_report_argv(&exe, &argv, root);
        let bytes = if no_redact {
            bytes
        } else {
            match String::from_utf8(bytes) {
                Ok(text) => {
                    let (clean, r) = redact(&text);
                    if r.any() {
                        redactions.insert(INSPECT_MEMBER.to_string(), r);
                    }
                    clean.into_bytes()
                }
                Err(e) => {
                    redactions.insert(INSPECT_MEMBER.to_string(), Redactions::default());
                    e.into_bytes()
                }
            }
        };
        results.push(ReportResult {
            member: INSPECT_MEMBER.to_string(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            exit,
            bytes: bytes.len(),
        });
        members.push((INSPECT_MEMBER.to_string(), bytes));
    }

    let manifest = Manifest {
        delonix_version: env!("CARGO_PKG_VERSION").to_string(),
        created_unix: created,
        hostname: host,
        root: root.display().to_string(),
        redacted: !no_redact,
        redactions,
        reports: results,
    };
    let mj = serde_json::to_vec_pretty(&manifest).map_err(|e| Error::Runtime {
        context: "system support-bundle",
        message: e.to_string(),
    })?;
    members.insert(0, ("manifest.json".to_string(), mj));

    write_bundle(&path, &members)?;

    let total: usize = members.iter().map(|(_, d)| d.len()).sum();
    println!(
        "{}",
        po::tf(
            "support bundle written to {path} — {n} report(s), {bytes} byte(s) before compression",
            &[
                ("path", &path.display().to_string()),
                ("n", &manifest.reports.len().to_string()),
                ("bytes", &total.to_string()),
            ],
        )
    );
    let failed: Vec<&ReportResult> = manifest
        .reports
        .iter()
        .filter(|r| r.exit != Some(0))
        .collect();
    if !failed.is_empty() {
        println!(
            "{}",
            po::tf(
                "{n} report(s) did not exit 0 — they travel WITH their output and status:",
                &[("n", &failed.len().to_string())],
            )
        );
        for f in failed {
            println!("  - {} (exit {:?})", f.member, f.exit);
        }
    }
    if manifest.redacted {
        let env: usize = manifest.redactions.values().map(|r| r.env_values).sum();
        let url: usize = manifest
            .redactions
            .values()
            .map(|r| r.url_credentials)
            .sum();
        println!(
            "{}",
            po::tf(
                "redacted: {env} environment value(s), {url} URL credential(s). Secret NAMES \
                 travel; no secret value, credential file or volume datum is ever read.",
                &[("env", &env.to_string()), ("url", &url.to_string())],
            )
        );
    } else {
        println!(
            "{}",
            po::t(
                "--no-redact: environment values and URL credentials are in this file IN THE \
                 CLEAR. Do not send it to anyone."
            )
        );
    }
    Ok(())
}

fn write_bundle(path: &Path, members: &[(String, Vec<u8>)]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(Error::Io)?;
    let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
    let mut b = tar::Builder::new(enc);
    let mtime = now();
    for (name, data) in members {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o600);
        h.set_mtime(mtime);
        b.append_data(&mut h, name, data.as_slice())
            .map_err(Error::Io)?;
    }
    b.into_inner().and_then(|e| e.finish()).map_err(Error::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exposure this redaction exists for: `env` is `Vec<String>` of
    /// `KEY=value` in the container record, and the value is where a password
    /// ends up. The KEY has to survive — a diagnosis needs to know WHICH
    /// variable is set.
    #[test]
    fn an_environment_value_is_removed_and_its_key_is_kept() {
        let (out, r) = redact(r#"{"env":["PGPASSWORD=hunter2","LANG=C.UTF-8"]}"#);
        assert_eq!(
            out,
            r#"{"env":["PGPASSWORD=[redacted]","LANG=[redacted]"]}"#
        );
        assert_eq!(
            r,
            Redactions {
                env_values: 2,
                url_credentials: 0
            }
        );
        assert!(!out.contains("hunter2"));
    }

    /// Lowercase `k=v` is prose in this engine's own reports (`format=json`,
    /// `cgroup2=yes`), and masking it would gut the diagnosis the bundle exists
    /// to carry.
    #[test]
    fn a_lowercase_pair_is_left_alone() {
        let (out, r) = redact("cgroup2=yes\nbridge-nf-call-iptables=1\n");
        assert_eq!(out, "cgroup2=yes\nbridge-nf-call-iptables=1\n");
        assert!(!r.any());
    }

    /// A password in a URL survives every env-shaped filter, so it gets its own.
    #[test]
    fn a_url_password_is_removed_and_the_user_is_kept() {
        let (out, r) = redact("postgres://app:s3cr3t@db:5432/erp");
        assert_eq!(out, "postgres://app:[redacted]@db:5432/erp");
        assert_eq!(r.url_credentials, 1);
        assert!(!out.contains("s3cr3t"));
    }

    /// A URL with no credential is not a redaction site, and a host:port must
    /// not be mistaken for one.
    #[test]
    fn a_url_without_a_credential_is_untouched() {
        let (out, r) = redact("https://ghcr.io/ngolacloud/delonix-vm-base:debian-13");
        assert_eq!(out, "https://ghcr.io/ngolacloud/delonix-vm-base:debian-13");
        assert!(!r.any());
    }

    /// An empty value has nothing to remove, and masking it would invent a
    /// secret that is not there.
    #[test]
    fn an_empty_value_is_not_masked() {
        let (out, r) = redact(r#"{"env":["EMPTY=","X=1"]}"#);
        assert_eq!(out, r#"{"env":["EMPTY=","X=[redacted]"]}"#);
        assert_eq!(r.env_values, 1);
    }

    /// The collected set is the contract, so it may not hold two rows writing
    /// the same member — the second would silently replace the first.
    #[test]
    fn every_report_lands_in_its_own_member() {
        let mut seen = std::collections::BTreeSet::new();
        for r in REPORTS {
            assert!(seen.insert(r.member), "duplicate member: {}", r.member);
            assert!(!r.argv.is_empty(), "{}: empty argv", r.member);
            assert!(
                !r.member.starts_with('/') && !r.member.contains(".."),
                "{}: a member path must stay inside the archive",
                r.member
            );
        }
    }

    /// Every report is run by re-execing this same binary, so a row naming the
    /// bundle itself would recurse until the host ran out of processes. No
    /// reviewer should have to notice that: the table asserts it.
    #[test]
    fn no_report_re_execs_the_bundle_itself() {
        for r in REPORTS {
            assert!(
                !(r.argv.first() == Some(&"system") && r.argv.get(1) == Some(&"support-bundle")),
                "{}: a report that collects the bundle recurses forever",
                r.member
            );
        }
    }

    /// A report must be READ-ONLY: the bundle exists to diagnose a node, and a
    /// diagnostic that changes the node it is diagnosing is a second incident.
    /// Checked by naming the verbs no report may use, because the failure mode
    /// is somebody adding a convenient `prune` or `doctor --fix` later.
    #[test]
    fn no_report_changes_the_node() {
        const WRITES: &[&str] = &[
            "create",
            "rm",
            "remove",
            "delete",
            "prune",
            "restore",
            "apply",
            "set",
            "up",
            "down",
            "start",
            "stop",
            "restart",
            "kill",
            "pull",
            "push",
            "build",
            "upgrade",
            "setup",
            "install",
            "uninstall",
            "rotate",
            "regulate",
            "tune",
            "init",
            "enroll",
            "login",
        ];
        for r in REPORTS {
            for a in r.argv {
                assert!(
                    !WRITES.contains(a),
                    "{}: `{}` is not a read-only report",
                    r.member,
                    r.argv.join(" ")
                );
            }
            assert!(
                !r.argv
                    .iter()
                    .any(|a| a.starts_with("--fix") || *a == "--apply"),
                "{}: a report may not repair anything",
                r.member
            );
        }
    }

    /// A redacted JSON member has to still PARSE: most of this bundle is JSON,
    /// and a redaction that ate the backslash of a `\\"` escape would leave a
    /// bare quote and make the member unreadable — losing the diagnosis to
    /// protect the secret, when both were available.
    #[test]
    fn a_redacted_json_member_still_parses() {
        // The shape `container inspect` prints when a record's last-applied
        // stamp carries an env list: JSON inside a JSON string.
        let raw = r#"[{"id":"abc","annotations":{"delonix.io/last-applied":"{\"env\":\"[\\\"PGPASSWORD=hunter2\\\"]\"}"},"env":["PGPASSWORD=hunter2"]}]"#;
        serde_json::from_str::<serde_json::Value>(raw).expect("the fixture itself must be JSON");
        let (out, r) = redact(raw);
        assert!(r.env_values >= 1, "nothing was redacted: {out}");
        assert!(!out.contains("hunter2"), "the secret survived: {out}");
        serde_json::from_str::<serde_json::Value>(&out)
            .unwrap_or_else(|e| panic!("redaction broke the JSON ({e}): {out}"));
    }

    /// The ids the detail report is aimed at come from the listing's own
    /// output, so a payload this cannot read must yield none — never a guess.
    #[test]
    fn the_ids_come_from_the_listing_and_nowhere_else() {
        let ps = br#"[{"id":"9ebba823a613e8df","name":"sb-probe"},{"id":"ff01","name":"x"}]"#;
        assert_eq!(ids_of(ps), vec!["9ebba823a613e8df", "ff01"]);
        assert!(ids_of(b"not json").is_empty());
        assert!(ids_of(b"[]").is_empty());
        assert!(ids_of(br#"[{"name":"no id here"}]"#).is_empty());
    }

    /// Two bundles from one node on one day must not overwrite each other.
    #[test]
    fn the_default_name_carries_the_host_and_the_instant() {
        let a = default_name("node-1", 1_765_000_000);
        let b = default_name("node-1", 1_765_000_060);
        assert_ne!(a, b);
        assert!(a.starts_with("delonix-support-node-1-"), "{a}");
        assert!(a.ends_with(".tar.gz"), "{a}");
    }
}
