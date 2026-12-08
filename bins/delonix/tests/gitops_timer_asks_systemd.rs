//! A `kind: GitOpsSource` whose timer systemd lost must be re-enabled by a
//! re-apply — the unit FILES are not evidence that the timer runs.
//!
//! THE DEFECT THIS LOCKS. `gitops::install_timer` rewrites the two unit files
//! only when their content differs, and gated BOTH `systemctl daemon-reload`
//! and `systemctl enable --now` on that same `changed` flag. So the only oracle
//! the engine ever consulted about a running timer was the file it had written
//! itself. Every way for systemd's state to diverge while the files stay right
//! left the source unreconciled for good — a crash between the `fs::write` and
//! the `daemon-reload`, a hand `systemctl --user disable --now`, a `mask`, units
//! restored from a backup — and the condition LATCHED, because the only trigger
//! for repair was a file difference that would never come again.
//!
//! Measured 2026-12-08 on `develop` (6f9eaff6) with a `systemctl` on PATH that
//! logged its argv: the first apply made two calls (`daemon-reload`, then
//! `enable --now …timer`); a second apply of the SAME document made **zero**
//! while still printing `timer every 1h`. Truncating a unit file made the third
//! apply call both again — so the hole was never atomicity, it was asking the
//! wrong oracle.
//!
//! THE SHAPE OF THE FIX keeps the property the function's own doc defends — a
//! pass that re-applies its own source must not reload the manager every fire —
//! by splitting the two gates: `daemon-reload` stays tied to the file change,
//! `enable --now` is tied to `systemctl is-enabled` AND `is-active`.
//!
//! No systemd is touched: a `systemctl` shim first on PATH answers the probe
//! from a marker file the test controls, and `XDG_CONFIG_HOME` puts the units in
//! the temp dir. The two controls below are the ones that would fail if the fix
//! were «always enable» or «always reload».

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const UNIT: &str = "delonix-gitops-default.auditoria.timer";

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    /// A node with a local git source, a `systemctl` shim on PATH and its own
    /// `XDG_CONFIG_HOME`. The shim logs every argv and answers `is-enabled` /
    /// `is-active` with success only while [`Node::systemd_runs_the_timer`] has
    /// placed the marker — which is how the test plays «systemd lost it».
    fn new() -> Self {
        let node = Node {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(node.dir.path().join("shim")).unwrap();
        let shim = node.dir.path().join("shim/systemctl");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> {log}\n\
                 for a in \"$@\"; do\n\
                 \x20 if [ \"$a\" = is-enabled ] || [ \"$a\" = is-active ]; then\n\
                 \x20   [ -f {live} ] && exit 0 || exit 1\n\
                 \x20 fi\n\
                 done\n\
                 exit 0\n",
                log = node.log().display(),
                live = node.live_marker().display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        node.seed_source();
        node
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("systemctl.log")
    }

    fn live_marker(&self) -> PathBuf {
        self.dir.path().join("timer-live")
    }

    fn unit_dir(&self) -> PathBuf {
        self.dir.path().join("xdg/systemd/user")
    }

    /// The git repository the source points at, plus the document that declares
    /// it. Registration does not fetch, but the url must be a real repository
    /// for the document to be the one an operator would write.
    fn seed_source(&self) {
        let repo = self.dir.path().join("repo");
        std::fs::create_dir_all(repo.join("manifests")).unwrap();
        std::fs::write(
            repo.join("manifests/app.yaml"),
            "apiVersion: core.delonix.io/v1beta1\nkind: Config\nmetadata:\n  \
             name: gitops-teste\ndata:\n  chave: valor\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q", "-b", "principal", "."],
            vec!["config", "user.email", "teste@exemplo.ao"],
            vec!["config", "user.name", "teste"],
            vec!["add", "manifests/app.yaml"],
            vec!["commit", "-qm", "manifesto"],
        ] {
            let out = Command::new("git")
                .current_dir(&repo)
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        std::fs::write(
            self.dir.path().join("source.yaml"),
            format!(
                "apiVersion: core.delonix.io/v1beta1\nkind: GitOpsSource\n\
                 metadata:\n  name: auditoria\n  namespace: default\nspec:\n  \
                 source:\n    url: file://{repo}\n    ref: refs/heads/principal\n    \
                 path: manifests\n    interval: 1h\n  sync:\n    automated: true\n",
                repo = repo.display(),
            ),
        )
        .unwrap();
    }

    fn systemd_runs_the_timer(&self) -> &Self {
        std::fs::write(self.live_marker(), "").unwrap();
        self
    }

    fn systemd_lost_the_timer(&self) -> &Self {
        let _ = std::fs::remove_file(self.live_marker());
        self
    }

    fn forget_calls(&self) -> &Self {
        let _ = std::fs::remove_file(self.log());
        self
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.dir.path().join("shim").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_delonix"))
            .env("NO_COLOR", "1")
            .env("PATH", path)
            .env("XDG_CONFIG_HOME", self.dir.path().join("xdg"))
            .env("DELONIX_ROOT", self.dir.path().join("root"))
            .env("DELONIX_NET_RUNTIME_DIR", self.dir.path().join("net"))
            .args(args)
            .output()
            .unwrap()
    }

    fn apply(&self) -> String {
        let f = self.dir.path().join("source.yaml");
        let out = self.run(&[
            "stack",
            "apply",
            "-f",
            f.to_str().unwrap(),
            "--name",
            "bootstrap",
        ]);
        assert!(
            out.status.success(),
            "apply failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

/// The verb of one logged invocation: the first argument that is not `--user`.
/// Counting by substring would make `is-enabled` an `enable` — it did, on the
/// first run of this file, and the two controls accused the fix of a bug that
/// was in the assertion.
fn verb(call: &str) -> &str {
    call.split_whitespace()
        .find(|a| *a != "--user")
        .unwrap_or_default()
}

fn times(calls: &[String], v: &str) -> usize {
    calls.iter().filter(|c| verb(c) == v).count()
}

fn enables(calls: &[String]) -> usize {
    times(calls, "enable")
}

fn reloads(calls: &[String]) -> usize {
    times(calls, "daemon-reload")
}

/// How many times the engine ASKED systemd about the timer, rather than reading
/// the file it wrote itself.
fn probes(calls: &[String]) -> usize {
    times(calls, "is-enabled") + times(calls, "is-active")
}

fn unit_file(dir: &Path) -> PathBuf {
    dir.join(UNIT)
}

/// CONTROL. The first apply writes both units and tells systemd about them.
#[test]
fn the_first_apply_writes_the_units_and_enables_the_timer() {
    let n = Node::new();
    n.systemd_lost_the_timer();
    let out = n.apply();

    assert!(out.contains("timer every 1h"), "apply said: {out}");
    assert!(unit_file(&n.unit_dir()).exists(), "no timer unit written");
    let calls = n.calls();
    assert_eq!(reloads(&calls), 1, "calls: {calls:?}");
    assert_eq!(enables(&calls), 1, "calls: {calls:?}");
    assert!(
        calls.iter().any(|c| c.contains(UNIT)),
        "the enable did not name the timer: {calls:?}"
    );
}

/// THE DEFECT. The files already match, so nothing is rewritten — and before the
/// fix that silenced the enable too, leaving a timer systemd is not running
/// while the apply reported `timer every 1h`.
#[test]
fn a_re_apply_re_enables_a_timer_systemd_lost() {
    let n = Node::new();
    n.systemd_runs_the_timer();
    n.apply();
    let before = std::fs::read_to_string(unit_file(&n.unit_dir())).unwrap();

    n.systemd_lost_the_timer().forget_calls();
    n.apply();

    assert_eq!(
        std::fs::read_to_string(unit_file(&n.unit_dir())).unwrap(),
        before,
        "the unit file must not have changed — the whole point is that it matched",
    );
    let calls = n.calls();
    assert_eq!(
        enables(&calls),
        1,
        "a timer systemd lost was not re-enabled: {calls:?}",
    );
    assert_eq!(
        reloads(&calls),
        0,
        "the manager was reloaded for units that did not change: {calls:?}",
    );
}

/// CONTROL for «always enable». With the timer already enabled and active, a
/// re-apply of the same document must leave the manager completely alone — the
/// property `install_timer`'s own doc defends, since a pass re-applies its own
/// source on every fire.
#[test]
fn a_re_apply_touches_nothing_when_systemd_already_runs_the_timer() {
    let n = Node::new();
    n.systemd_runs_the_timer();
    n.apply();

    n.forget_calls();
    let out = n.apply();

    assert!(out.contains("timer every 1h"), "apply said: {out}");
    let calls = n.calls();
    assert_eq!(enables(&calls), 0, "calls: {calls:?}");
    assert_eq!(reloads(&calls), 0, "calls: {calls:?}");
    assert_eq!(
        probes(&calls),
        2,
        "the engine must ASK systemd (is-enabled AND is-active) before concluding \
         the timer runs: {calls:?}",
    );
}

/// CONTROL for «never reload». A unit file that lost its tail — the torn write
/// this audit started from — is rewritten, and THAT is what reloads the manager.
#[test]
fn a_truncated_unit_is_rewritten_and_reloads_the_manager() {
    let n = Node::new();
    n.systemd_runs_the_timer();
    n.apply();

    let p = unit_file(&n.unit_dir());
    let whole = std::fs::read_to_string(&p).unwrap();
    std::fs::write(&p, &whole[..20]).unwrap();
    n.forget_calls();
    n.apply();

    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        whole,
        "the truncated unit was not repaired",
    );
    let calls = n.calls();
    assert_eq!(reloads(&calls), 1, "calls: {calls:?}");
    assert_eq!(enables(&calls), 1, "calls: {calls:?}");
}
