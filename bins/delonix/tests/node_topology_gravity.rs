//! ADR-0117 on the declarative path: the refusal is about ONE resource, and the
//! plan survives it.
//!
//! THE DEFECT THIS LOCKS. The rule was first enforced by returning an error from
//! `node::desired`. `stack::desired_of` propagates with `?` across all 28 stack
//! Kinds, so one blocked node answered `stack plan` and `stack diff` with a single
//! error and NO PLAN AT ALL — measured on the commit before this file existed, on
//! the very manifest `plan_and_apply` below uses: the `Config/cfg1` that was about
//! to be created was invisible. The operator who most needs to read the plan, the
//! one moving a region with data on the disk, was the one who could not.
//!
//! These run the real binary against a temp `DELONIX_ROOT`, because what is being
//! tested is the wiring between three layers (the rule in `delonix-model`, the
//! planner in `delonix-stack`, the CLI in this binary) and a unit test of any one
//! of them would have stayed green through the defect. The exit code, the stdout
//! plan and the stderr refusal are the contract.

use std::path::PathBuf;
use std::process::{Command, Output};

/// A node with its own state root, so a volume created here is gravity nowhere else.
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
            "`{}` failed: {}",
            args.join(" "),
            String::utf8_lossy_both(&out)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn manifest(&self, name: &str, body: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p
    }
}

trait Both {
    fn utf8_lossy_both(out: &Output) -> String;
}

impl Both for String {
    fn utf8_lossy_both(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }
}

/// The ONE line that names `needle`, so an assertion proves the refusal landed on
/// the offending resource and not merely that the word appears somewhere in the
/// output. A plan that names the right label on the wrong line is still wrong.
fn line_naming<'a>(text: &'a str, needle: &str) -> &'a str {
    let hits: Vec<&str> = text.lines().filter(|l| l.contains(needle)).collect();
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one line naming {needle:?}, found {}:\n{text}",
        hits.len()
    );
    hits[0]
}

const NODE_IN_LIS: &str = "\
apiVersion: delonix.io/v1
kind: Node
metadata:
  name: n1
  labels:
    topology.delonix.io/region: eu-lis
";

/// A region change the rule refuses, in the same file as a resource it says nothing
/// about: the shape that made the whole plan disappear.
const MOVE_PLUS_A_BYSTANDER: &str = "\
apiVersion: delonix.io/v1
kind: Node
metadata:
  name: n1
  labels:
    topology.delonix.io/region: eu-por
---
apiVersion: delonix.io/v1
kind: Config
metadata:
  name: cfg1
spec:
  data:
    k: v
";

/// A node declared in `eu-lis` holding one local volume — gravity, by ADR-0117.
fn node_with_data() -> Node {
    let n = Node::new();
    let first = n.manifest("a.yaml", NODE_IN_LIS);
    n.ok(&["stack", "apply", "-f", first.to_str().unwrap()]);
    n.ok(&["volume", "create", "db"]);
    n
}

#[test]
fn a_blocked_region_change_does_not_hide_the_rest_of_the_plan() {
    let n = node_with_data();
    let f = n.manifest("b.yaml", MOVE_PLUS_A_BYSTANDER);
    let plan = n.ok(&["stack", "plan", "-f", f.to_str().unwrap()]);

    // The point of the change: the bystander is still planned.
    let bystander = line_naming(&plan, "Config/cfg1");
    assert!(
        bystander.contains('+'),
        "the Config must still be planned as a create: {bystander}"
    );

    // And the node carries the refusal, with the label and both values named — a
    // reason that says «refused» without saying which label is not actionable.
    let node = line_naming(&plan, "Node/n1");
    for part in [
        "topology.delonix.io/region",
        "eu-lis",
        "eu-por",
        "db",
        "ADR-0117",
    ] {
        assert!(
            node.contains(part),
            "the refusal line must name {part:?}: {node}"
        );
    }
}

#[test]
fn the_apply_is_refused_with_the_rules_own_code_and_writes_nothing() {
    let n = node_with_data();
    let f = n.manifest("b.yaml", MOVE_PLUS_A_BYSTANDER);
    let out = n.run(&["stack", "apply", "-f", f.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(!out.status.success(), "the apply must be refused: {stderr}");
    assert_ne!(
        out.status.code(),
        Some(101),
        "a panic, not a refusal: {stderr}"
    );

    // DX-5004 and not the generic DX-5601 of `stack::refusal`. The code is what an
    // operator greps for and what carries the remedy; «belongs to another stack or
    // only to the provider» is not what happened and names no way out.
    let err = line_naming(&stderr, "error[");
    assert!(err.contains("DX-5004"), "wrong code: {err}");
    assert!(
        err.contains("delonix backup"),
        "the remedy must survive the upgrade: {err}"
    );

    // Nothing changed: the node keeps the region it had, and the bystander — which
    // the plan had every intention of creating — was not created either. The node is
    // 27th of 28 in apply order, so a refusal that fired only at its own write would
    // have left the other 26 kinds' resources behind.
    let record = std::fs::read_to_string(n.dir.path().join("root/node/node.json")).unwrap();
    assert!(
        record.contains("eu-lis"),
        "the region was rewritten: {record}"
    );
    assert!(
        !record.contains("eu-por"),
        "the region was rewritten: {record}"
    );
    let replan = n.ok(&["stack", "plan", "-f", f.to_str().unwrap()]);
    assert!(
        line_naming(&replan, "Config/cfg1").contains('+'),
        "the bystander was created despite the refusal"
    );
}

#[test]
fn an_empty_node_changes_region_freely() {
    // The last step of the only safe relocation sequence (cordon, drain, move the
    // hardware, relabel), and the reason ADR-0117 D3 needs no override flag. Without
    // this case a gate that refused every relabel would pass the two tests above.
    let n = Node::new();
    let first = n.manifest("a.yaml", NODE_IN_LIS);
    n.ok(&["stack", "apply", "-f", first.to_str().unwrap()]);
    let f = n.manifest("b.yaml", MOVE_PLUS_A_BYSTANDER);
    let plan = n.ok(&["stack", "plan", "-f", f.to_str().unwrap()]);
    assert!(
        !plan.contains("ADR-0117"),
        "a node with no data must not be refused: {plan}"
    );
    n.ok(&["stack", "apply", "-f", f.to_str().unwrap()]);
    let record = std::fs::read_to_string(n.dir.path().join("root/node/node.json")).unwrap();
    assert!(
        record.contains("eu-por"),
        "the relabel did not land: {record}"
    );
}
