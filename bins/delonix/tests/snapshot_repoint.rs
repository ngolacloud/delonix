//! Re-pointing a `kind: Snapshot` destroys the snapshot it held, so it needs saying so
//! and asking.
//!
//! THE DEFECT THIS LOCKS. `snapshot::apply_one` re-points by calling
//! `backend_remove(prev)` — it DELETES the snapshot the record names — and then takes
//! the new one. While `targetKind`/`targetName`/`snapshotName` were live fields,
//! changing one word in a manifest was planned as `~ Snapshot/bk  targetName: db →
//! other`, reported `1 to update`, exited 0, and left `volume snapshot ls db` empty.
//! Measured on `develop` before the fix: 123 B before, nothing after.
//!
//! It is the ADR-0117 shape with the sign flipped. There, a label claimed a move the
//! engine had not performed and the bytes stayed put; here the bytes are deleted. And a
//! snapshot is what an operator reaches for after every other mistake, so destroying one
//! in silence removes the recovery path itself.
//!
//! The fix is the engine's own idiom and not a new concept: the three fields are cold, so
//! the re-point is an `Action::Replace` — "destroyed and recreated. Refused unless
//! explicitly asked for". The same judgement `kind: Volume`'s `parent` already carries,
//! for a weaker reason: repointing a share orphans bytes, repointing a Snapshot deletes
//! them.
//!
//! This runs the real binary: the plan's wording, the exit code and whether the artifact
//! is still on disk afterwards are the contract. A unit test of `apply_one` would not
//! have caught it, because `apply_one` does exactly what it says — the defect was in
//! which action the PLANNER chose for it.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    fn new() -> Self {
        Node {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_delonix"))
            .env("NO_COLOR", "1")
            .env("DELONIX_ROOT", self.dir.path().join("root"))
            .env("DELONIX_NET_RUNTIME_DIR", self.dir.path().join("net"))
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "`{}` failed:\n{}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn manifest(&self, name: &str, body: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    /// Whether the volume still has a snapshot called `snap` — read through the CLI,
    /// because what is on the backend is the question, not what the record claims.
    fn has_snapshot(&self, volume: &str, snap: &str) -> bool {
        self.ok(&["volume", "snapshot", "ls", volume])
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(snap))
    }
}

const AT_DB: &str = "\
apiVersion: delonix.io/v1
kind: Snapshot
metadata:
  name: bk
spec:
  targetKind: Volume
  targetName: db
  snapshotName: s1
";

const AT_OTHER: &str = "\
apiVersion: delonix.io/v1
kind: Snapshot
metadata:
  name: bk
spec:
  targetKind: Volume
  targetName: other
  snapshotName: s1
";

/// Two volumes, data in the first, and a declared snapshot of it.
fn with_a_snapshot_of_db() -> Node {
    let n = Node::new();
    n.ok(&["volume", "create", "db"]);
    n.ok(&["volume", "create", "other"]);
    std::fs::write(
        n.dir.path().join("root/volumes/db/_data/f.txt"),
        "the only copy\n",
    )
    .unwrap();
    let f = n.manifest("a.yaml", AT_DB);
    n.ok(&["stack", "apply", "-f", f.to_str().unwrap()]);
    assert!(n.has_snapshot("db", "s1"), "the fixture took no snapshot");
    n
}

#[test]
fn repointing_a_snapshot_is_planned_as_a_replace_and_not_an_update() {
    let n = with_a_snapshot_of_db();
    let f = n.manifest("b.yaml", AT_OTHER);
    let plan = n.ok(&["stack", "plan", "-f", f.to_str().unwrap()]);

    let line = plan
        .lines()
        .find(|l| l.contains("Snapshot/bk"))
        .unwrap_or_else(|| panic!("no plan line for Snapshot/bk:\n{plan}"));
    // `-/+` is the replace marker; `~` was what it used to print.
    assert!(
        line.contains("-/+"),
        "a re-point must read as a replace, not an update: {line}"
    );
    assert!(
        line.contains("targetName"),
        "the plan must name the field that forces it: {line}"
    );
    assert!(
        plan.contains("1 to replace"),
        "the summary must say replace:\n{plan}"
    );
}

#[test]
fn an_unauthorised_repoint_is_refused_and_the_snapshot_survives() {
    let n = with_a_snapshot_of_db();
    let f = n.manifest("b.yaml", AT_OTHER);
    let out = n.run(&["stack", "apply", "-f", f.to_str().unwrap()]);
    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(!out.status.success(), "the apply must be refused:\n{both}");
    assert_ne!(
        out.status.code(),
        Some(101),
        "a panic, not a refusal:\n{both}"
    );
    assert!(
        both.contains("--replace Snapshot/bk"),
        "the refusal must name the flag that authorises it:\n{both}"
    );
    // The point of all of it.
    assert!(
        n.has_snapshot("db", "s1"),
        "the snapshot of db was destroyed by a refused apply"
    );
    assert!(
        !n.has_snapshot("other", "s1"),
        "a refused apply took a snapshot of the new target anyway"
    );
}

#[test]
fn an_authorised_repoint_still_works() {
    // The flag is the decision, not a wall: `--replace` means «yes, destroy the old
    // one». Without this case, a Kind frozen against every re-point would pass the two
    // tests above, and the operator would have no way through at all.
    let n = with_a_snapshot_of_db();
    let f = n.manifest("b.yaml", AT_OTHER);
    n.ok(&[
        "stack",
        "apply",
        "-f",
        f.to_str().unwrap(),
        "--replace",
        "Snapshot/bk",
    ]);
    assert!(n.has_snapshot("other", "s1"), "the re-point did not happen");
    assert!(
        !n.has_snapshot("db", "s1"),
        "the old artifact was kept, so `--replace` no longer does what it says"
    );
}

#[test]
fn an_unchanged_snapshot_is_still_a_noop() {
    // A cold Kind must not turn every re-apply into a refused replace: `stack apply` of
    // the SAME manifest is how a GitOps loop runs, and it has to stay quiet.
    let n = with_a_snapshot_of_db();
    let f = n.manifest("again.yaml", AT_DB);
    let plan = n.ok(&["stack", "plan", "-f", f.to_str().unwrap()]);
    assert!(
        !plan.contains("1 to replace"),
        "re-applying an unchanged Snapshot plans a replace:\n{plan}"
    );
    n.ok(&["stack", "apply", "-f", f.to_str().unwrap()]);
    assert!(
        n.has_snapshot("db", "s1"),
        "a no-op apply lost the snapshot"
    );
}
