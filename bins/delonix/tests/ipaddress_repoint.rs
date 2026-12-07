//! A `kind: IPAddress` whose re-point is REFUSED must still hold the address it
//! had.
//!
//! THE DEFECT THIS LOCKS. `ipaddress::apply_one` used to release the previous
//! lease and only then reserve the new one. `ipam::reserve` is deliberately
//! fail-closed in four ways — the address already leased to another id, an address
//! of the VM DHCP pool, an address outside the prefix, the `flock` unavailable —
//! and on any of them the claim was left with NO lease while its record still
//! named the old address. Measured on `develop` before the fix: re-pointing
//! `claim-a` onto the address `claim-b` held was refused with DX-5308 and rc=5,
//! `claim-a`'s lease on its OWN old address had gone from the ledger, and a third
//! `IPAddress` then claimed that address with rc=0 — two declared records naming
//! one address, which is the single thing this Kind exists to refuse.
//!
//! The module's own invariant says the record "never names a claim that did not
//! take"; the re-point path broke it from the other side, leaving a record that
//! named a claim which no longer held. And `ippool`'s `Mode::Move`, the sibling
//! this Kind is modelled on, already documents the correct order 100 lines away:
//! "The new lease is already on disk; only now is the old one given back, so a
//! failure in between leaves the claimant with an address, never with none."
//!
//! WHY THE CONTROL MATTERS AS MUCH AS THE REGRESSION. The fix reserves first and
//! then gives back the old lease only when the ledger still says it IS the old
//! address — because several prefixes share one registry file, and there `reserve`
//! has already replaced this id's single entry. A fix that simply stopped
//! releasing would pass the regression test and leak a lease on every move, so
//! `a_successful_repoint_moves_the_lease` is not decoration: both addresses it
//! uses are in the SAME `/24`, which is exactly the case where a careless release
//! would take back the lease just made.
//!
//! This runs the real binary. The contract is what the two views say afterwards —
//! the records (`get ipaddresses`) and the ledger (`network ipam ls`) — and above
//! all whether anyone else can take the address.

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

    fn apply(&self, name: &str, body: &str) -> Output {
        let f = self.manifest(name, body);
        self.run(&["stack", "apply", "-f", f.to_str().unwrap()])
    }

    /// The address the RECORD of `name` claims, by the column that carries it.
    fn record_address(&self, name: &str) -> Option<String> {
        self.ok(&["get", "ipaddresses"])
            .lines()
            .find(|l| l.split_whitespace().next() == Some(name))
            .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
    }

    /// Every address the LEDGER holds a lease for, by the IP column.
    ///
    /// Read from `network ipam ls` and not from the JSON under `ipam/`: the file
    /// name comes from `registry_key`, so a test that spelled it would be testing
    /// the key scheme instead of the lease. The ID column is truncated for
    /// width, which is why this matches on the address.
    fn leased_addresses(&self) -> Vec<String> {
        self.ok(&["network", "ipam", "ls"])
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().nth(2).map(str::to_owned))
            .collect()
    }
}

const POOL_AND_TWO_CLAIMS: &str = "\
---
apiVersion: networking.delonix.io/v1beta1
kind: IPPool
metadata: { name: edge }
spec:
  addresses: [\"198.51.100.0/24\"]
  announce: local
---
apiVersion: networking.delonix.io/v1beta1
kind: IPAddress
metadata: { name: claim-a }
spec:
  address: 198.51.100.42
  pool: edge
---
apiVersion: networking.delonix.io/v1beta1
kind: IPAddress
metadata: { name: claim-b }
spec:
  address: 198.51.100.43
  pool: edge
";

/// `claim-a` re-pointed onto the address `claim-b` already holds.
const CLAIM_A_ONTO_B: &str = "\
---
apiVersion: networking.delonix.io/v1beta1
kind: IPAddress
metadata: { name: claim-a }
spec:
  address: 198.51.100.43
  pool: edge
";

/// `claim-a` re-pointed onto a FREE address of the same pool — and so of the same
/// registry file.
const CLAIM_A_ONTO_FREE: &str = "\
---
apiVersion: networking.delonix.io/v1beta1
kind: IPAddress
metadata: { name: claim-a }
spec:
  address: 198.51.100.50
  pool: edge
";

/// A third claim on the address `claim-a` declares.
const INTRUDER: &str = "\
---
apiVersion: networking.delonix.io/v1beta1
kind: IPAddress
metadata: { name: intruder }
spec:
  address: 198.51.100.42
  pool: edge
";

/// A pool and two claims out of it, with the ledger backing both.
fn with_two_claims() -> Node {
    let n = Node::new();
    let out = n.apply("base.yaml", POOL_AND_TWO_CLAIMS);
    assert!(
        out.status.success(),
        "the fixture did not apply:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let leased = n.leased_addresses();
    assert!(
        leased.contains(&"198.51.100.42".to_string())
            && leased.contains(&"198.51.100.43".to_string()),
        "the fixture took no leases: {leased:?}"
    );
    n
}

#[test]
fn a_refused_repoint_leaves_the_claim_holding_its_old_address() {
    let n = with_two_claims();

    let out = n.apply("conflict.yaml", CLAIM_A_ONTO_B);
    assert!(
        !out.status.success(),
        "re-pointing onto an address another claim holds was ACCEPTED"
    );

    // The record never moved — that half always worked.
    assert_eq!(
        n.record_address("claim-a").as_deref(),
        Some("198.51.100.42"),
        "the record of claim-a changed under a refused apply"
    );
    // The ledger still backs it. THIS is what the old order lost.
    assert!(
        n.leased_addresses().contains(&"198.51.100.42".to_string()),
        "the refused apply gave back claim-a's own lease: {:?}",
        n.leased_addresses()
    );
    // And the only consequence that matters to an operator: nobody else can take
    // the address claim-a still declares.
    let out = n.apply("intruder.yaml", INTRUDER);
    assert!(
        !out.status.success(),
        "a third IPAddress took 198.51.100.42, which claim-a still declares:\n{}",
        String::from_utf8_lossy(&out.stdout),
    );
}

#[test]
fn a_successful_repoint_moves_the_lease() {
    let n = with_two_claims();

    let out = n.apply("move.yaml", CLAIM_A_ONTO_FREE);
    assert!(
        out.status.success(),
        "re-pointing onto a free address of the same pool failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    assert_eq!(
        n.record_address("claim-a").as_deref(),
        Some("198.51.100.50"),
        "the record did not follow the move"
    );
    let leased = n.leased_addresses();
    assert!(
        leased.contains(&"198.51.100.50".to_string()),
        "the new lease is not in the ledger: {leased:?}"
    );
    // The old one is given back, and `claim-b`'s is untouched: one claim, one
    // address, and no lease held by nobody.
    assert!(
        !leased.contains(&"198.51.100.42".to_string()),
        "the old lease was kept as well as the new one: {leased:?}"
    );
    assert!(
        leased.contains(&"198.51.100.43".to_string()),
        "claim-b lost its lease: {leased:?}"
    );
    // The address really is free again: the intruder that the refused case must
    // turn away is accepted here.
    let out = n.apply("intruder.yaml", INTRUDER);
    assert!(
        out.status.success(),
        "198.51.100.42 was released but still cannot be claimed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
