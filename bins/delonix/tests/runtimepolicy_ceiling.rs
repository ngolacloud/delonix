//! A `kind: RuntimePolicy` manifest may raise or tighten the node's ceiling,
//! and may NEVER lower it.
//!
//! THE DECISION THIS LOCKS (owner, 2026-12-08). The module doc of
//! `cmd/policy.rs` has always said it — "What it must NEVER do is lower it
//! […] the only way down is the imperative `PolicyCmd::Unset`" — while also
//! saying that "stack apply can raise or tighten the ceiling like any other
//! field-converging Kind". Prose and code disagreed: `apply_one` overwrote
//! `policy.json` from the document without ever reading it, so an explicit
//! `denyPrivileged: false` over a stored `true` was applied with rc=0. The
//! protection that did exist covered only ABSENCE (`teardown: false`,
//! `ownable: false`), so that a `destroy` or a `--prune` could not silently
//! reopen the node; an explicit edit walked straight through. No test pinned
//! either reading, and no integration test touched this Kind at all.
//!
//! WHY THE DIRECTION OF EACH FIELD MATTERS. The fifteen fields do not point the
//! same way. A `deny*` flag is part of the ceiling, so `true -> false` is a
//! lowering. A grant (`allowSourceCheckOptOut`, `allowedPassthroughDevices`,
//! `allowedSourcePrefixes`, `allowedEgressPrefixes`) is an exception TO the
//! ceiling, so GROWING one is the lowering and shrinking it is a tightening.
//! And a restriction allowlist (`allowedRegistries`, `allowedImageUrlHosts`)
//! inverts again: empty means "no opinion", so emptying one lifts the
//! restriction entirely. A check that treated every list alike would refuse
//! tightenings and wave lowerings through.
//!
//! WHAT THESE TESTS ARE FOR. Each of the three shapes is pinned in the
//! direction that must be REFUSED, and each has a control in the direction that
//! must be ACCEPTED — a check that simply refused every update would pass the
//! refusals alone. They run the real binary against a private state root, and
//! read the ceiling back through `describe`, because what matters is the file
//! the engine will enforce from, not the message printed about it.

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

    fn root(&self) -> PathBuf {
        self.dir.path().join("root")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_delonix"))
            .env("NO_COLOR", "1")
            .env("DELONIX_ROOT", self.root())
            .env("DELONIX_NET_RUNTIME_DIR", self.dir.path().join("net"))
            .args(args)
            .output()
            .unwrap()
    }

    fn apply(&self, name: &str, body: &str) -> Output {
        let p = self.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        self.run(&["stack", "apply", "-f", p.to_str().unwrap()])
    }

    /// The ceiling actually on disk, as the engine will read it.
    ///
    /// Read from `policy.json` and not from the apply's own output: the output
    /// says what was asked for, the file says what is in force, and the whole
    /// point of the refusal is that those two can differ.
    fn policy_json(&self) -> serde_json::Value {
        let raw = std::fs::read_to_string(self.root().join("policy.json"))
            .expect("policy.json should exist");
        serde_json::from_str(&raw).expect("policy.json should parse")
    }

    fn plan(&self, name: &str, body: &str, extra: &[&str]) -> Output {
        let p = self.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        let mut args = vec!["stack", "plan", "-f", p.to_str().unwrap()];
        args.extend_from_slice(extra);
        self.run(&args)
    }

    /// The node's event log, or an empty string when nothing was ever written.
    fn events(&self) -> String {
        let mut out = String::new();
        for e in walk(&self.root()) {
            out.push_str(&std::fs::read_to_string(e).unwrap_or_default());
        }
        out
    }

    /// Applies `body` and asserts it was accepted, returning nothing: the
    /// fixtures are only useful when they took.
    fn must_apply(&self, name: &str, body: &str) {
        let out = self.apply(name, body);
        assert!(
            out.status.success(),
            "`{name}` should have been accepted:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

fn manifest(spec: &str) -> String {
    format!(
        "---\napiVersion: policy.delonix.io/v1beta1\nkind: RuntimePolicy\nmetadata: {{ name: node }}\nspec:\n{spec}"
    )
}

/// Refused, and the ceiling on disk is untouched. Returns the refusal's stderr
/// so a caller can assert on what the operator is told.
fn refused(n: &Node, name: &str, spec: &str) -> String {
    let before = n.policy_json();
    let out = n.apply(name, &manifest(spec));
    assert!(
        !out.status.success(),
        "lowering the ceiling was ACCEPTED:\n{}",
        String::from_utf8_lossy(&out.stdout),
    );
    assert_eq!(
        n.policy_json(),
        before,
        "the apply was refused and policy.json changed anyway"
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A deny flag is part of the ceiling: switching it off is the plainest
/// lowering there is.
#[test]
fn switching_a_deny_rule_off_is_refused() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest("  denyPrivileged: true\n  denyHostNetwork: true\n"),
    );
    assert_eq!(n.policy_json()["denyPrivileged"], serde_json::json!(true));

    let err = refused(
        &n,
        "down.yaml",
        "  denyPrivileged: false\n  denyHostNetwork: true\n",
    );
    // The operator has to be told WHICH field moved and where the way down is;
    // a bare "refused" sends them to read the source.
    assert!(
        err.contains("denyPrivileged"),
        "the refusal must name the field: {err}"
    );
    assert!(
        err.contains("policy unset"),
        "the refusal must name the way down: {err}"
    );
}

/// `warn` keeps every rule and stops refusing anything.
#[test]
fn turning_enforce_into_warn_is_refused() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest("  mode: enforce\n  denyPrivileged: true\n"),
    );
    let err = refused(&n, "down.yaml", "  mode: warn\n  denyPrivileged: true\n");
    assert!(err.contains("mode"), "{err}");
}

/// A grant is an exception TO the ceiling, so growing one lowers it.
#[test]
fn widening_a_grant_is_refused() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest("  denyPrivateEgress: true\n  allowedEgressPrefixes: [\"10.1.0.0/16\"]\n"),
    );
    let err = refused(
        &n,
        "down.yaml",
        "  denyPrivateEgress: true\n  allowedEgressPrefixes: [\"10.1.0.0/16\", \"192.168.0.0/16\"]\n",
    );
    assert!(err.contains("allowedEgressPrefixes"), "{err}");
}

/// An allowlist inverts: empty is "no opinion", the most permissive state of
/// all, so emptying one lifts the restriction.
#[test]
fn emptying_a_restriction_allowlist_is_refused() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest("  allowedRegistries: [\"ghcr.io\"]\n"),
    );
    let err = refused(&n, "down.yaml", "  allowedRegistries: []\n");
    assert!(err.contains("allowedRegistries"), "{err}");
}

/// THE CONTROLS. A check that refused every update would pass every test
/// above; these are what make the refusals mean something.
#[test]
fn tightening_is_accepted_in_every_shape() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest(
            "  mode: warn\n  denyPrivileged: false\n  allowedRegistries: []\n  \
             denyPrivateEgress: true\n  allowedEgressPrefixes: [\"10.1.0.0/16\", \"192.168.0.0/16\"]\n",
        ),
    );

    // All four directions at once: warn -> enforce, a deny switched ON, an
    // allowlist created where there was no opinion, and a grant taken away.
    n.must_apply(
        "up.yaml",
        &manifest(
            "  mode: enforce\n  denyPrivileged: true\n  allowedRegistries: [\"ghcr.io\"]\n  \
             denyPrivateEgress: true\n  allowedEgressPrefixes: [\"10.1.0.0/16\"]\n",
        ),
    );

    let p = n.policy_json();
    assert_eq!(p["mode"], serde_json::json!("enforce"));
    assert_eq!(p["denyPrivileged"], serde_json::json!(true));
    assert_eq!(p["allowedRegistries"], serde_json::json!(["ghcr.io"]));
    assert_eq!(
        p["allowedEgressPrefixes"],
        serde_json::json!(["10.1.0.0/16"]),
        "the grant that was taken away is still in the file"
    );
}

/// Absent means absent. With no `policy.json` there is no ceiling to lower, so
/// the first apply on a fresh node writes whatever it says — including a
/// permissive policy. Getting this wrong would make the Kind unusable.
#[test]
fn the_first_apply_on_a_node_with_no_ceiling_is_accepted() {
    let n = Node::new();
    n.must_apply(
        "base.yaml",
        &manifest("  mode: warn\n  denyPrivileged: false\n"),
    );
    assert_eq!(n.policy_json()["mode"], serde_json::json!("warn"));
}

/// Re-applying the SAME document must stay green: a converging Kind is applied
/// again on every `stack apply`, and a comparison that called equality a
/// lowering would break every pipeline that runs twice.
#[test]
fn re_applying_the_same_document_is_accepted() {
    let n = Node::new();
    let doc = manifest(
        "  mode: enforce\n  denyPrivileged: true\n  allowedRegistries: [\"ghcr.io\"]\n  \
         allowSourceCheckOptOut: false\n",
    );
    n.must_apply("base.yaml", &doc);
    n.must_apply("again.yaml", &doc);
    n.must_apply("third.yaml", &doc);
    assert_eq!(n.policy_json()["denyPrivileged"], serde_json::json!(true));
}

/// Every `events.jsonl` under a state root, at any depth: the layout is the
/// engine's business, and a test that spelled it would break on a move.
fn walk(root: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == "events.jsonl") {
                out.push(p);
            }
        }
    }
    out
}

/// THE PLAN MUST NOT LIE. Before this, `stack plan` printed an `Update` with
/// "1 field(s) to update" for a document the apply would refuse — and
/// `--detailed-exitcode`, which exists to be a CI drift gate, answered 2
/// ("there are changes") for a plan no apply would ever carry out.
#[test]
fn the_plan_shows_the_refusal_instead_of_an_update() {
    let n = Node::new();
    n.must_apply("base.yaml", &manifest("  denyPrivileged: true\n"));

    let out = n.plan("down.yaml", &manifest("  denyPrivileged: false\n"), &[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The row carries THIS rule's wording, not the generic ownership conflict —
    // «belongs to another stack» would be false here and names no way out. The
    // DX-7803 number rides on the error the apply and `--detailed-exitcode`
    // raise, not on the plan row, which carries the `reason` string.
    assert!(
        text.contains("lower the ceiling"),
        "the plan must carry the rule's own reason: {text}"
    );
    assert!(
        !text.contains("another stack"),
        "the plan gave the generic ownership conflict: {text}"
    );
    assert!(
        text.contains("denyPrivileged"),
        "the plan must name the field that would move: {text}"
    );
    assert!(
        text.contains("in conflict"),
        "the summary must not read as an ordinary update: {text}"
    );
    // One row, one line: the refusal names every field that moved, so its error
    // is multi-line by design and the plan has to flatten it.
    let row = text
        .lines()
        .find(|l| l.contains("RuntimePolicy/node"))
        .unwrap_or("");
    assert!(
        row.contains("policy unset"),
        "the row lost the remedy when the reason was flattened: {row:?}"
    );
}

/// A drift gate must not go green on a plan the apply refuses.
#[test]
fn the_drift_gate_does_not_answer_zero() {
    let n = Node::new();
    n.must_apply("base.yaml", &manifest("  denyPrivileged: true\n"));

    let out = n.plan(
        "down.yaml",
        &manifest("  denyPrivileged: false\n"),
        &["--detailed-exitcode"],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "`plan --detailed-exitcode` answered 0 for a plan `apply` would refuse"
    );
    // And not 2 either: "there are changes" is the answer that made a gate
    // proceed to an apply that then failed.
    assert_ne!(out.status.code(), Some(2), "answered «there are changes»");
    // And the error it answers with is this rule's, by number.
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("DX-7803"),
        "the drift gate must fail with this rule's own code: {text}"
    );
}

/// A PLAN WRITES NOTHING. The apply's refusal leaves an event, because a
/// ceiling that refuses something leaves a record; a plan that refuses nothing
/// and changes nothing must leave the log exactly as it found it. This is why
/// the error and the event are separate functions.
#[test]
fn planning_a_refusal_writes_no_event() {
    let n = Node::new();
    n.must_apply("base.yaml", &manifest("  denyPrivileged: true\n"));
    let before = n.events();

    n.plan("down.yaml", &manifest("  denyPrivileged: false\n"), &[]);
    assert_eq!(
        n.events(),
        before,
        "`stack plan` wrote to the node's event log"
    );

    // The apply, by contrast, records it.
    n.apply("down.yaml", &manifest("  denyPrivileged: false\n"));
    assert!(
        n.events().contains("policy-lowering-refused"),
        "the apply's refusal left no record"
    );
}

/// A plan that RAISES the ceiling is an ordinary update, not a refusal — the
/// control for the three tests above.
#[test]
fn a_plan_that_tightens_is_an_ordinary_update() {
    let n = Node::new();
    n.must_apply("base.yaml", &manifest("  denyPrivileged: false\n"));

    let out = n.plan("up.yaml", &manifest("  denyPrivileged: true\n"), &[]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "a tightening plan failed: {text}");
    assert!(
        !text.contains("DX-7803"),
        "a tightening was planned as a refusal: {text}"
    );
}
