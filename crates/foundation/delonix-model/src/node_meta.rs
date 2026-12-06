//! The node record (ADR-0101, A6): the node's operator-declared scheduling state —
//! placement labels, taints, the cordon flag and an optional overcommit ratio — in the
//! one crate BOTH the CLI reconciler (`delonix-stack`, through the `kind: Node` apply)
//! and the node API (`delonix-node-api`, through the `SetNode*` RPCs) depend on. The two
//! writers therefore share one type, one on-disk path ([`record_path`]) and one version
//! rule (reusing [`crate::versioning`], the same reason that module lives here).
//!
//! Pure — no I/O, and that is a layering rule, not a limitation: this module owns the
//! *shape*, the *path*, the *stamp*, the *bytes* ([`encode`]) and what a missing or
//! damaged file MEANS ([`decode_read`], which takes the read's result rather than
//! performing it). Each writer is left with the syscall and nothing else, so there is no
//! rule for one of them to drift on. It did not start this way: each writer had its own
//! JSON and its own damaged-record error, and the two had already diverged — the same
//! way, and for the same reason, that ADR-0115 §3 had to pull `replace_user_labels` and
//! the topology checks in here after they diverged first. Node metadata is **single-phase**: the write both sets and realizes the
//! desired spec (there is no reconcile loop behind it), so the stamp sets
//! `observedGeneration == generation` — the CLI happy path of ADR-0090, not the
//! two-phase node-API split of ADR-0099.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::versioning;
use crate::{Error, Result};

/// The `apiVersion` the node record is stored under — the `kind: Node` group (ADR-0086
/// D7). It stays `v1beta1`; A6 promotes `Node` from Reserved to live but not to `v1`.
pub const API_VERSION: &str = "core.delonix.io/v1beta1";

/// The closed set of taint effects a control plane and the node agree on.
pub const TAINT_EFFECTS: [&str; 3] = ["NoSchedule", "PreferNoSchedule", "NoExecute"];

/// A taint repels workloads that do not tolerate it. Advertised by the node and honoured
/// by the control-plane scheduler — the node does NOT enforce tolerations (ADR-0101 §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taint {
    pub key: String,
    #[serde(default)]
    pub value: String,
    pub effect: String,
}

/// Operator-declared CPU/memory overcommit ratios (ADR-0101 §5). A ratio of `2.0` means
/// the control plane may place twice the measured allocatable. The engine has no
/// node-level overcommit of its own, so this is purely the operator's declaration —
/// absent (`None`) leaves it `unmeasured` in `Capacity`, never a silent `1.0`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Overcommit {
    pub cpu: f64,
    pub memory: f64,
}

/// The node record's `spec`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSpec {
    pub taints: Vec<Taint>,
    /// The cordon flag. `true` = schedulable (the default for a fresh node); `false` =
    /// cordoned, and the node refuses a new workload create (ADR-0101 §3).
    pub schedulable: bool,
    pub unschedulable_reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overcommit: Option<Overcommit>,
}

impl Default for NodeSpec {
    /// A fresh node is **schedulable**, unlabelled and untainted — not a cordoned one.
    fn default() -> Self {
        Self {
            taints: Vec::new(),
            schedulable: true,
            unschedulable_reason: String::new(),
            overcommit: None,
        }
    }
}

/// The record metadata: placement labels (k8s-aligned — node labels are metadata, not
/// spec) and the `delonix.io/*` version annotations [`crate::versioning`] reads and
/// advances.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeMetadata {
    /// The record's name — the node's identity for the reconcile pairing of a
    /// `kind: Node` apply. Empty on a record first written by a `node/v1` RPC; the
    /// declarative apply sets it. Cosmetic for the node API (which reports the live
    /// hostname), it only keys the CLI reconciler.
    pub name: String,
    /// Placement labels. The reconciler's own bookkeeping labels (`delonix.io/*`) may
    /// also live here; they are filtered from the user-facing surface and from the
    /// version counter (both below).
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
}

/// The reconciler's own label/annotation prefix. Keys under it are bookkeeping
/// (`delonix.io/stack`, `.../managed-by`, `.../generation`…), never user data.
pub const RESERVED_PREFIX: &str = "delonix.io/";

/// The user-facing placement labels: the record's labels minus the reconciler's own
/// `delonix.io/*` bookkeeping. What `GetNodeInfo` returns and what the version counter
/// hashes — so stamping ownership never looks like a relabel.
pub fn user_labels(labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    labels
        .iter()
        .filter(|(k, _)| !k.starts_with(RESERVED_PREFIX))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The label map a **full replace of the user labels** must produce: `requested` minus
/// anything under [`RESERVED_PREFIX`], plus the reconciler's own bookkeeping as `stored`
/// holds it.
///
/// One function because there are two writers and they had drifted (ADR-0115 §3): the
/// declarative `kind: Node` apply did this by hand and the `node/v1` `SetNodeLabels` RPC
/// assigned the whole map, which DELETED the `delonix.io/*` keys that tell a later
/// `stack apply` the record is managed. A rule implemented twice is a rule that will
/// diverge again; this is the rule.
///
/// A caller cannot write bookkeeping through either surface, and cannot delete it either:
/// it is the reconciler's, and only the reconciler's.
pub fn replace_user_labels(
    stored: &BTreeMap<String, String>,
    requested: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut labels = user_labels(requested);
    labels.extend(
        stored
            .iter()
            .filter(|(key, _)| key.starts_with(RESERVED_PREFIX))
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    labels
}

/// The prefix the topology vocabulary lives under (ADR-0115). Closed: a key under it
/// that is not one of [`TOPOLOGY_KEYS`] is refused, because a misspelled placement key
/// that is silently accepted is a record that claims to say where a node is and does not.
pub const TOPOLOGY_PREFIX: &str = "topology.delonix.io/";

/// The node's region — the coarse placement domain. Required before a zone means anything.
pub const TOPOLOGY_REGION: &str = "topology.delonix.io/region";

/// The node's zone — a subdivision of [`TOPOLOGY_REGION`], and only meaningful with it.
///
/// **A «site» is a zone** (owner, 2026-12-05). There is no `topology.delonix.io/site`
/// and there must not be one: the word *site* is the operational name for this same
/// thing, and ADR-0114's open question #2 exists precisely so the first consumer does
/// not invent a second spelling for it. A recovery unit, a failure domain and a site
/// are all this key.
///
/// That is also why a zone-only move is as serious as a region move (ADR-0117): if a
/// zone were a rack inside one failure domain, relabelling it would be cosmetic — it is
/// not, it is the unit a site recovery restores, so claiming a node is in a zone whose
/// data it does not hold misleads a recovery, not just a scheduler.
pub const TOPOLOGY_ZONE: &str = "topology.delonix.io/zone";

/// Every key the topology prefix accepts, in the order an error lists them.
pub const TOPOLOGY_KEYS: [&str; 2] = [TOPOLOGY_REGION, TOPOLOGY_ZONE];

/// The dictionary number every topology refusal carries (ADR-0115 §4, ADR-0043): one
/// `type` for the whole class on the REST encoding, exit 1 on the CLI.
pub const TOPOLOGY_CODE: u16 = 1001;

/// `true` for a topology value this engine accepts: the DNS-label rule (ADR-0011), reused
/// rather than invented a second time — a region name ends up in a DNS zone, a VIP's
/// hostname or a cluster name often enough that accepting what DNS cannot carry is a trap.
///
/// 1–63 characters of lowercase letters, digits and `-`, starting and ending with a letter
/// or a digit. Empty is NOT valid: a key that claims to say something and says nothing is
/// the defect this vocabulary exists to stop (absent is absent, and is fine).
pub fn valid_topology_value(value: &str) -> bool {
    if value.is_empty() || value.len() > 63 {
        return false;
    }
    let ok_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if !value.chars().all(ok_char) {
        return false;
    }
    let edge = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    value.starts_with(edge) && value.ends_with(edge)
}

/// Validates the topology vocabulary in a label map, for BOTH writers of the record
/// (ADR-0115 §3): the declarative `kind: Node` apply and the `node/v1` `SetNodeLabels`
/// RPC call this before writing anything, so an invalid map is refused whole.
///
/// Pure, and deliberately silent about every label that is not under
/// [`TOPOLOGY_PREFIX`]: this validates a vocabulary, it does not police other people's
/// labels. Three refusals, each with its own sentence:
///
/// * an unknown key under the prefix — the two that exist are named in the message;
/// * a value that is not a DNS label, empty included;
/// * a zone without a region — a subdivision of nothing cannot be compared, scheduled on
///   or spread across, and a consumer reading it would have to guess what it subdivides.
pub fn validate_topology(labels: &BTreeMap<String, String>) -> Result<()> {
    let refuse = |message: String| Error::coded(TOPOLOGY_CODE, Error::Invalid(message));

    for (key, value) in labels {
        if !key.starts_with(TOPOLOGY_PREFIX) {
            continue;
        }
        if !TOPOLOGY_KEYS.contains(&key.as_str()) {
            return Err(refuse(format!(
                "label '{key}': '{TOPOLOGY_PREFIX}' is a reserved vocabulary and accepts only \
                 {} and {} — rename the key or drop the prefix",
                TOPOLOGY_REGION, TOPOLOGY_ZONE
            )));
        }
        if !valid_topology_value(value) {
            return Err(refuse(format!(
                "label '{key}': '{value}' is not a valid value — 1 to 63 characters of \
                 lowercase letters, digits and '-', starting and ending with a letter or a digit \
                 (a region travels into DNS names, so it must be a DNS label)"
            )));
        }
    }

    if labels.contains_key(TOPOLOGY_ZONE) && !labels.contains_key(TOPOLOGY_REGION) {
        return Err(refuse(format!(
            "label '{TOPOLOGY_ZONE}' without '{TOPOLOGY_REGION}': a zone is a subdivision of a \
             region, and a zone on its own says nothing a consumer can place work by — \
             declare the region too, or drop the zone"
        )));
    }

    Ok(())
}

/// The node's declared region, when it declared one. `None` is "not declared", never a
/// default: a consumer that treats an absent region as a region places work by a guess.
pub fn region(labels: &BTreeMap<String, String>) -> Option<&str> {
    labels.get(TOPOLOGY_REGION).map(String::as_str)
}

/// The node's declared zone, when it declared one. Never present without [`region`]
/// in a record that passed [`validate_topology`].
pub fn zone(labels: &BTreeMap<String, String>) -> Option<&str> {
    labels.get(TOPOLOGY_ZONE).map(String::as_str)
}

// ---------------------------------------------------------------------------
// ADR-0117: a declared region is TRUE for as long as the node holds data.
//
// ADR-0115 validates a label's shape, and it does that in isolation: it is handed
// ONE map, the requested one, so it cannot see that a region is CHANGING. That was
// enough while nothing placed work by the label. ADR-0114's D1 = (a) ended that —
// the fleet lives above the engine and reads this label to decide where bytes go —
// so a region that changes while the bytes stay put is no longer a cosmetic error.
// It is the shape "loss of tenant data" takes in an engine that has no tenants:
// nothing is deleted, and something above acts on a lie about position.
// ---------------------------------------------------------------------------

/// `DX-5004 node.topology_change_refused` — the number this family refuses with.
///
/// Class **Conflict**, not InvalidArgument (which is what the thousands digit of
/// ADR-0115's `DX-1001` means): the write is well formed, and it is the node's own
/// state that refuses it. The two say different things to a caller — "you asked
/// wrong" versus "you may not ask this yet" — and only the second is worth retrying
/// after the data moves.
pub const TOPOLOGY_CHANGE_CODE: u16 = 5004;

/// What this node holds that a label cannot move: the local volumes whose bytes are
/// on this disk.
///
/// A volume on a network share is deliberately NOT here. Its bytes live somewhere
/// else, so it exerts no gravity on this node and must not block a relabel — the
/// distinction is the whole reason this is a measurement and not a volume count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalData {
    /// Names of the local volumes found, sorted. Only used to say WHICH in the refusal.
    pub volumes: Vec<String>,
    /// `true` when the measurement could not be taken at all (the store would not
    /// read). The rule then treats the node as holding data, on purpose: a relabel
    /// that is wrongly blocked is recoverable in one step, and a relabel that should
    /// have been blocked is not recoverable at all.
    pub unmeasured: bool,
}

impl LocalData {
    /// A node measured and found to hold nothing local.
    pub fn none() -> Self {
        Self::default()
    }

    /// The measurement failed — treated as holding data (fail closed).
    pub fn unmeasured() -> Self {
        Self {
            volumes: Vec::new(),
            unmeasured: true,
        }
    }

    /// Whether anything on this node pins it to where it physically is.
    pub fn holds(&self) -> bool {
        self.unmeasured || !self.volumes.is_empty()
    }

    /// The volumes named for a human, truncated so a node with 400 of them still
    /// produces a readable refusal.
    fn named(&self) -> String {
        if self.unmeasured {
            return "the local volume store could not be read".to_string();
        }
        let shown: Vec<&str> = self.volumes.iter().take(3).map(String::as_str).collect();
        let rest = self.volumes.len().saturating_sub(shown.len());
        let list = shown.join(", ");
        match rest {
            0 => format!("{} local volume(s): {list}", self.volumes.len()),
            n => format!(
                "{} local volume(s): {list} and {n} more",
                self.volumes.len()
            ),
        }
    }
}

/// The topology transitions `requested` makes against what is `stored`: an
/// already-declared key whose value CHANGES or DISAPPEARS.
///
/// A first declaration is not a transition — that is the node saying where it has
/// always been. An identical value is not one either, so a re-apply of the same
/// manifest is not a move (and must not be, or every converge would refuse).
///
/// `None` in the third slot means the key is being removed.
pub fn topology_transitions(
    stored: &BTreeMap<String, String>,
    requested: &BTreeMap<String, String>,
) -> Vec<(&'static str, String, Option<String>)> {
    TOPOLOGY_KEYS
        .iter()
        .filter_map(|key| {
            let was = stored.get(*key)?;
            match requested.get(*key) {
                Some(now) if now == was => None,
                Some(now) => Some((*key, was.clone(), Some(now.clone()))),
                None => Some((*key, was.clone(), None)),
            }
        })
        .collect()
}

/// **ADR-0117 §1.** Refuses a change or a removal of an already-declared
/// `region`/`zone` while the node holds local data.
///
/// Called by BOTH writers of the node record, before any write, from the same
/// function — the split ADR-0115 used and ADR-0101 promised: each surface measures
/// `local` through the port it already holds, and the judgement is made once, here.
///
/// An empty node may change region freely: that is the step at the end of the only
/// safe relocation sequence (cordon, drain, move the hardware, relabel), which is
/// why ADR-0117 D3 needs no override flag.
pub fn validate_topology_change(
    stored: &BTreeMap<String, String>,
    requested: &BTreeMap<String, String>,
    local: &LocalData,
) -> Result<()> {
    let moves = topology_transitions(stored, requested);
    if moves.is_empty() || !local.holds() {
        return Ok(());
    }
    let refuse = |message: String| Error::coded(TOPOLOGY_CHANGE_CODE, Error::Conflict(message));
    let (key, was, now) = &moves[0];
    let what = match now {
        Some(now) => format!(
            "this node says '{was}' and the write says '{now}', but a label does not move bytes"
        ),
        None => format!(
            "this node says '{was}' and the write drops the label — a node that stops saying where it is disappears from a placement decision that may be holding the only copy"
        ),
    };
    Err(refuse(format!(
        "label '{key}': {what}. This node holds {} whose data is on this disk, under <state_root>/volumes/<name>/_data, and something above this engine places work by this label (ADR-0114 D1a), so changing it would tell that consumer the data is somewhere it is not. Cordon the node, move the data off with `delonix backup`, and write the label then — an empty node changes region freely. ADR-0117.",
        local.named()
    )))
}

/// The persisted node record. Absent on disk ⇒ [`NodeRecord::default`]: schedulable,
/// unlabelled, unversioned — a fresh node, not an error.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeRecord {
    pub metadata: NodeMetadata,
    pub spec: NodeSpec,
}

/// The node record's path under a delonix state root — the one path BOTH writers use.
/// A pure join (no I/O): `<root>/node/node.json`.
pub fn record_path(root: &Path) -> PathBuf {
    root.join("node").join("node.json")
}

/// The record's bytes, as **both** writers must write them.
///
/// Pretty-printed, because this file is one an operator opens and edits by hand when a
/// node has to be fixed without the engine running; and identical from either surface,
/// because a declarative apply and a `SetNode*` RPC that produced different bytes for
/// the same record would make `git diff` on a backed-up state root unreadable.
pub fn encode(record: &NodeRecord) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(record).map_err(|e| Error::Invalid(format!("node record: {e}")))
}

/// The record, decoded from whatever a read of [`record_path`] returned.
///
/// **Three rules, and both writers need the same three:** present and parsable ⇒ the
/// record; absent ⇒ [`NodeRecord::default`], a fresh node and not an error; present and
/// unparsable ⇒ an error naming the path and the way out. The third is the one that
/// matters: a damaged record read as the default would report a CORDONED node as
/// schedulable, which is the fail-open the `unmeasured` doctrine refuses next door.
///
/// Still pure, and still no I/O: the caller does the read and hands the result in. What
/// moved here is the judgement, not the syscall.
///
/// It moved because the two writers had each written their own, and they had already
/// drifted — measured 2026-12-05: the node API said `node record <path> is damaged (…) —
/// restore it or remove it by hand`, the CLI said `node record is damaged (…)` with no
/// path and no remedy. The CLI's was also the only one of the five "is damaged" messages
/// in `bins/delonix/src/cmd` that broke the house form, so the surface a human uses
/// interactively was the one that said least. Nobody changed a rule; the second copy
/// simply never caught up with the first. That is what a second copy does, and it is why
/// ADR-0115 §3 already pulled `replace_user_labels` and the topology checks in here.
pub fn decode_read(read: std::io::Result<Vec<u8>>, path: &Path) -> Result<NodeRecord> {
    match read {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
            Error::Invalid(format!(
                "node record {} is damaged ({e}) — restore it or remove it by hand",
                path.display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(NodeRecord::default()),
        Err(e) => Err(Error::Invalid(format!(
            "node record {}: {e}",
            path.display()
        ))),
    }
}

impl NodeRecord {
    /// The field map that feeds the version counter (ADR-0090 `last-applied`): every
    /// dimension a `generation` bump is about. Labels are metadata, but a control plane
    /// treats a relabel as a desired change, so they count too. Stable (`BTreeMap`), so
    /// the same state always encodes the same string.
    pub fn version_fields(&self) -> BTreeMap<String, String> {
        let mut f = BTreeMap::new();
        f.insert("schedulable".to_string(), self.spec.schedulable.to_string());
        if !self.spec.unschedulable_reason.is_empty() {
            f.insert(
                "unschedulableReason".to_string(),
                self.spec.unschedulable_reason.clone(),
            );
        }
        if !self.spec.taints.is_empty() {
            f.insert(
                "taints".to_string(),
                serde_json::to_string(&self.spec.taints).unwrap_or_default(),
            );
        }
        if let Some(oc) = &self.spec.overcommit {
            f.insert(
                "overcommit".to_string(),
                format!("{}:{}", oc.cpu, oc.memory),
            );
        }
        let labels = user_labels(&self.metadata.labels);
        if !labels.is_empty() {
            f.insert(
                "labels".to_string(),
                serde_json::to_string(&labels).unwrap_or_default(),
            );
        }
        f
    }

    /// Stamp the record's version annotations for the state it now holds (ADR-0090,
    /// single-phase: `observedGeneration == generation`). Call AFTER mutating the record
    /// and BEFORE writing it: the counter bumps only when the applied state changed vs
    /// the one already stamped (the [`versioning::next_generation`] rule), so an idempotent
    /// write keeps the generation.
    pub fn stamp(&mut self) {
        let fields = self.version_fields();
        let encoded = versioning::encode_last_applied(&fields);
        let ann =
            versioning::version_annotations(&self.metadata.annotations, &encoded, API_VERSION);
        for (k, v) in ann {
            self.metadata.annotations.insert(k, v);
        }
        self.metadata
            .annotations
            .insert(versioning::LAST_APPLIED.to_string(), encoded);
    }

    /// The desired-spec counter off the record's annotations. `0` when never stamped.
    pub fn generation(&self) -> i64 {
        self.annotation_int(versioning::GENERATION)
    }

    /// The generation the node last realized. Single-phase, so it equals
    /// [`NodeRecord::generation`] after any stamp; `0` when never stamped.
    pub fn observed_generation(&self) -> i64 {
        self.annotation_int(versioning::OBSERVED_GENERATION)
    }

    fn annotation_int(&self, key: &str) -> i64 {
        self.metadata
            .annotations
            .get(key)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record survives the round trip both writers now share.
    #[test]
    fn encode_then_decode_round_trips_every_dimension() {
        let mut r = NodeRecord::default();
        r.metadata.name = "n1".into();
        r.spec.schedulable = false;
        r.spec.unschedulable_reason = "maintenance".into();
        r.spec.taints = vec![Taint {
            key: "dedicated".into(),
            value: "db".into(),
            effect: "NoSchedule".into(),
        }];
        r.spec.overcommit = Some(Overcommit {
            cpu: 2.0,
            memory: 1.5,
        });
        r.metadata
            .labels
            .insert("topology.delonix.io/region".into(), "eu-lis".into());
        r.stamp();

        let bytes = encode(&r).unwrap();
        let back = decode_read(Ok(bytes.clone()), Path::new("/x/node/node.json")).unwrap();
        assert_eq!(back, r, "a dimension was lost in the round trip");

        // Pretty, because an operator edits this file by hand when the engine cannot run.
        let text = String::from_utf8(bytes).unwrap();
        assert!(
            text.contains('\n'),
            "the record must be pretty-printed: {text}"
        );
    }

    /// Absent ⇒ a fresh node, not an error: this is what enrollment reads.
    #[test]
    fn an_absent_record_decodes_to_a_fresh_node() {
        let absent = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let r = decode_read(Err(absent), Path::new("/x/node/node.json")).unwrap();
        assert_eq!(r, NodeRecord::default());
        assert!(r.spec.schedulable);
    }

    /// Damaged ⇒ an error that names the path and the way out.
    ///
    /// Reading it as the default would report a CORDONED node as schedulable, which is
    /// the fail-open this crate refuses next door. The assertion is on the path being IN
    /// the message because that is the half the CLI's own copy had lost: it said
    /// `node record is damaged (…)` and left the operator to guess which file.
    #[test]
    fn a_damaged_record_is_an_error_naming_the_path_and_the_remedy() {
        let err = decode_read(Ok(b"{ not json".to_vec()), Path::new("/x/node/node.json"))
            .expect_err("a damaged record must not read as the default");
        let message = err.to_string();
        assert!(message.contains("/x/node/node.json"), "{message}");
        assert!(
            message.contains("restore it or remove it by hand"),
            "{message}"
        );
    }

    /// Any read error that is NOT «absent» is an error too — fail closed.
    ///
    /// Without this case, a record the process cannot read (wrong owner after a restore,
    /// a mount that went away) would decode to «fresh, schedulable node» and the engine
    /// would accept work on a host it was told to cordon.
    #[test]
    fn an_unreadable_record_is_not_treated_as_absent() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = decode_read(Err(denied), Path::new("/x/node/node.json"))
            .expect_err("only NotFound may decode to the default");
        assert!(err.to_string().contains("/x/node/node.json"), "{err}");
    }

    #[test]
    fn default_node_is_schedulable_and_unversioned() {
        let r = NodeRecord::default();
        assert!(r.spec.schedulable, "a fresh node must be schedulable");
        assert_eq!(r.generation(), 0);
        assert_eq!(r.observed_generation(), 0);
        assert!(r.metadata.labels.is_empty());
    }

    #[test]
    fn record_path_is_the_shared_join() {
        let p = record_path(Path::new("/var/lib/delonix"));
        assert!(p.ends_with("node/node.json"));
    }

    #[test]
    fn stamp_bumps_on_change_keeps_on_idempotent_write_single_phase() {
        let mut r = NodeRecord::default();
        r.stamp();
        assert_eq!(r.generation(), 1);
        // Single-phase: observed equals generation right away.
        assert_eq!(r.observed_generation(), 1);

        // An idempotent re-stamp of the same state keeps the generation.
        r.stamp();
        assert_eq!(r.generation(), 1);

        // A cordon is a desired change: generation rises, observed stays equal.
        r.spec.schedulable = false;
        r.spec.unschedulable_reason = "maintenance".to_string();
        r.stamp();
        assert_eq!(r.generation(), 2);
        assert_eq!(r.observed_generation(), 2);

        // Relabel bumps too.
        r.metadata
            .labels
            .insert("zone".to_string(), "lis1".to_string());
        r.stamp();
        assert_eq!(r.generation(), 3);
    }

    #[test]
    fn record_round_trips_through_json() {
        let mut r = NodeRecord::default();
        r.metadata
            .labels
            .insert("gpu".to_string(), "true".to_string());
        r.spec.taints.push(Taint {
            key: "dedicated".to_string(),
            value: "ml".to_string(),
            effect: "NoSchedule".to_string(),
        });
        r.spec.overcommit = Some(Overcommit {
            cpu: 2.0,
            memory: 1.5,
        });
        r.stamp();
        let raw = serde_json::to_string(&r).unwrap();
        let back: NodeRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, r);
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn replace_user_labels_swaps_user_data_and_keeps_bookkeeping() {
        let stored = labels(&[
            ("delonix.io/stack", "s"),
            ("delonix.io/managed-by", "m"),
            ("old", "x"),
        ]);
        let requested = labels(&[(TOPOLOGY_REGION, "luanda"), ("gpu", "true")]);
        let out = replace_user_labels(&stored, &requested);

        assert_eq!(out.get("delonix.io/stack").map(String::as_str), Some("s"));
        assert_eq!(
            out.get("delonix.io/managed-by").map(String::as_str),
            Some("m")
        );
        assert_eq!(out.get(TOPOLOGY_REGION).map(String::as_str), Some("luanda"));
        assert!(
            !out.contains_key("old"),
            "user labels are REPLACED, not merged"
        );
    }

    #[test]
    fn a_caller_can_neither_write_nor_delete_reconciler_bookkeeping() {
        let stored = labels(&[("delonix.io/stack", "mine")]);
        // Asking for a different value, and for the key to be gone, both fail to take.
        let out = replace_user_labels(&stored, &labels(&[("delonix.io/stack", "theirs")]));
        assert_eq!(
            out.get("delonix.io/stack").map(String::as_str),
            Some("mine")
        );
        let gone = replace_user_labels(&stored, &BTreeMap::new());
        assert_eq!(
            gone.get("delonix.io/stack").map(String::as_str),
            Some("mine")
        );
    }

    #[test]
    fn a_map_without_the_topology_prefix_is_not_policed() {
        // This validates a vocabulary; it does not judge other people's labels.
        let free = labels(&[("gpu", "TRUE"), ("region", "Luanda"), ("rack", "")]);
        assert!(validate_topology(&free).is_ok());
    }

    #[test]
    fn a_region_alone_is_valid_and_readable() {
        let l = labels(&[(TOPOLOGY_REGION, "luanda")]);
        validate_topology(&l).expect("a region on its own is a complete declaration");
        assert_eq!(region(&l), Some("luanda"));
        assert_eq!(zone(&l), None);
    }

    #[test]
    fn a_region_and_its_zone_are_valid_together() {
        let l = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "lda-1")]);
        validate_topology(&l).expect("a zone with its region is the full declaration");
        assert_eq!(region(&l), Some("luanda"));
        assert_eq!(zone(&l), Some("lda-1"));
    }

    #[test]
    fn a_zone_without_its_region_is_refused_and_says_why() {
        let l = labels(&[(TOPOLOGY_ZONE, "lda-1")]);
        let err = validate_topology(&l).expect_err("a zone subdivides nothing without a region");
        let text = err.to_string();
        assert!(
            text.contains(TOPOLOGY_ZONE) && text.contains(TOPOLOGY_REGION),
            "the refusal must name BOTH keys so the remedy is in the message: {text}"
        );
        assert_eq!(err.number(), TOPOLOGY_CODE);
    }

    #[test]
    fn an_uppercase_region_is_refused_because_dns_cannot_carry_it() {
        // The whole reason for the vocabulary: `luanda` and `Luanda` must not both exist.
        let err = validate_topology(&labels(&[(TOPOLOGY_REGION, "Luanda")]))
            .expect_err("a region travels into DNS names");
        assert_eq!(err.number(), TOPOLOGY_CODE);
        assert!(
            err.to_string().contains("Luanda"),
            "the refusal must quote the value it refused"
        );
    }

    #[test]
    fn an_empty_region_is_a_refusal_not_an_absence() {
        let err = validate_topology(&labels(&[(TOPOLOGY_REGION, "")]))
            .expect_err("a key that claims to say something and says nothing");
        assert_eq!(err.number(), TOPOLOGY_CODE);
        // ...while declaring nothing at all is fine.
        assert!(validate_topology(&BTreeMap::new()).is_ok());
    }

    #[test]
    fn an_unknown_key_under_the_prefix_is_refused_and_lists_the_two_that_exist() {
        let err = validate_topology(&labels(&[("topology.delonix.io/regiao", "luanda")]))
            .expect_err("the prefix is closed, so a typo cannot pretend to mean something");
        let text = err.to_string();
        assert!(
            text.contains(TOPOLOGY_REGION) && text.contains(TOPOLOGY_ZONE),
            "the refusal must name the keys that DO exist: {text}"
        );
        assert_eq!(err.number(), TOPOLOGY_CODE);
    }

    #[test]
    fn value_shape_is_the_dns_label_rule() {
        for good in ["a", "luanda", "lda-1", "eu-west-1", "a9", &"x".repeat(63)] {
            assert!(valid_topology_value(good), "must accept {good:?}");
        }
        for bad in [
            "",
            "-lda",
            "lda-",
            "Luanda",
            "lda_1",
            "lda.1",
            "lda 1",
            &"x".repeat(64),
        ] {
            assert!(!valid_topology_value(bad), "must refuse {bad:?}");
        }
    }

    #[test]
    fn a_relabel_to_a_topology_key_bumps_the_generation() {
        // Topology is operator-declared desired state, so it must count like any other
        // label — it lives on the visible side of `user_labels`, not in the bookkeeping.
        let mut r = NodeRecord::default();
        r.stamp();
        let before = r.generation();
        r.metadata
            .labels
            .insert(TOPOLOGY_REGION.to_string(), "luanda".to_string());
        r.stamp();
        assert_eq!(r.generation(), before + 1);
        assert_eq!(
            user_labels(&r.metadata.labels)
                .get(TOPOLOGY_REGION)
                .map(String::as_str),
            Some("luanda"),
            "topology must be visible to a control plane, not filtered as bookkeeping"
        );
    }

    #[test]
    fn absent_fields_deserialize_to_schedulable_default() {
        // A record written before a field existed, or a minimal hand-made one.
        let back: NodeRecord = serde_json::from_str("{}").unwrap();
        assert!(back.spec.schedulable);
        assert!(back.spec.taints.is_empty());
        assert!(back.spec.overcommit.is_none());
    }

    // ---- ADR-0117: a declared region is true while the node holds data ----

    fn with_data(names: &[&str]) -> LocalData {
        LocalData {
            volumes: names.iter().map(|n| n.to_string()).collect(),
            unmeasured: false,
        }
    }

    #[test]
    fn a_first_declaration_is_not_a_move_even_with_data_on_the_disk() {
        // The node saying where it has ALWAYS been. Refusing this would make a
        // populated node impossible to place at all.
        let stored = labels(&[]);
        let requested = labels(&[(TOPOLOGY_REGION, "luanda")]);
        assert!(validate_topology_change(&stored, &requested, &with_data(&["db"])).is_ok());
    }

    #[test]
    fn re_applying_the_same_manifest_is_not_a_move() {
        // Every converge re-applies the desired state. If an identical value counted
        // as a transition, a populated node would refuse its own steady state.
        let stored = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "a")]);
        assert!(validate_topology_change(&stored, &stored, &with_data(&["db"])).is_ok());
    }

    #[test]
    fn changing_the_region_on_a_node_with_local_data_is_refused_by_name() {
        let stored = labels(&[(TOPOLOGY_REGION, "luanda")]);
        let requested = labels(&[(TOPOLOGY_REGION, "benguela")]);
        let err = validate_topology_change(&stored, &requested, &with_data(&["db", "cache"]))
            .expect_err("a region change on a node holding data must be refused");
        assert_eq!(err.number(), TOPOLOGY_CHANGE_CODE);
        let message = err.to_string();
        // Both values, so the operator can see which way the move went.
        assert!(message.contains("luanda"), "{message}");
        assert!(message.contains("benguela"), "{message}");
        // And WHICH data pins the node, not just that some does.
        assert!(message.contains("db"), "{message}");
    }

    #[test]
    fn an_empty_node_changes_region_freely() {
        // The last step of the only safe relocation: cordon, drain, move, relabel.
        // This is what makes ADR-0117 D3's «no override flag» workable.
        let stored = labels(&[(TOPOLOGY_REGION, "luanda")]);
        let requested = labels(&[(TOPOLOGY_REGION, "benguela")]);
        assert!(validate_topology_change(&stored, &requested, &LocalData::none()).is_ok());
    }

    #[test]
    fn dropping_a_declared_region_is_refused_too_and_says_why_it_differs() {
        let stored = labels(&[(TOPOLOGY_REGION, "luanda")]);
        let requested = labels(&[]);
        let err = validate_topology_change(&stored, &requested, &with_data(&["db"]))
            .expect_err("dropping a declared region on a populated node must be refused");
        assert_eq!(err.number(), TOPOLOGY_CHANGE_CODE);
        assert!(err.to_string().contains("drops the label"), "{err}");
    }

    #[test]
    fn a_zone_move_inside_the_same_region_is_still_a_move() {
        let stored = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "a")]);
        let requested = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "b")]);
        let err = validate_topology_change(&stored, &requested, &with_data(&["db"]))
            .expect_err("a zone change is a change of position too");
        assert_eq!(err.number(), TOPOLOGY_CHANGE_CODE);
        assert!(err.to_string().contains(TOPOLOGY_ZONE), "{err}");
    }

    #[test]
    fn an_unmeasured_store_refuses_rather_than_guesses() {
        // Fail closed: a blocked relabel is recoverable in one step, a wrong one is
        // not recoverable at all.
        let stored = labels(&[(TOPOLOGY_REGION, "luanda")]);
        let requested = labels(&[(TOPOLOGY_REGION, "benguela")]);
        let local = LocalData::unmeasured();
        assert!(
            local.holds(),
            "an unmeasured store must count as holding data"
        );
        let err = validate_topology_change(&stored, &requested, &local)
            .expect_err("an unmeasured store must refuse");
        assert_eq!(err.number(), TOPOLOGY_CHANGE_CODE);
        assert!(err.to_string().contains("could not be read"), "{err}");
    }

    #[test]
    fn a_network_share_does_not_pin_the_node() {
        // The caller filters shares out before building LocalData; this is the
        // property that filtering buys, stated where it can be read.
        assert!(!LocalData::none().holds());
        assert!(with_data(&["db"]).holds());
    }

    #[test]
    fn the_transition_list_names_only_what_actually_moved() {
        let stored = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "a")]);
        let requested = labels(&[(TOPOLOGY_REGION, "luanda"), (TOPOLOGY_ZONE, "b")]);
        let moves = topology_transitions(&stored, &requested);
        assert_eq!(moves.len(), 1, "the region did not move: {moves:?}");
        assert_eq!(moves[0].0, TOPOLOGY_ZONE);
        assert_eq!(moves[0].1, "a");
        assert_eq!(moves[0].2.as_deref(), Some("b"));
    }

    #[test]
    fn the_refusal_names_a_lot_of_volumes_without_printing_all_of_them() {
        let many: Vec<String> = (0..400).map(|i| format!("vol{i}")).collect();
        let local = LocalData {
            volumes: many,
            unmeasured: false,
        };
        let stored = labels(&[(TOPOLOGY_REGION, "luanda")]);
        let requested = labels(&[(TOPOLOGY_REGION, "benguela")]);
        let message = validate_topology_change(&stored, &requested, &local)
            .expect_err("still a refusal")
            .to_string();
        assert!(message.contains("400 local volume(s)"), "{message}");
        assert!(message.contains("and 397 more"), "{message}");
        assert!(
            !message.contains("vol399"),
            "the whole list leaked: {message}"
        );
    }
    #[test]
    fn there_is_no_site_key_because_a_site_is_a_zone() {
        // Owner, 2026-12-05: «site são zones». The decision is fixed HERE and not only
        // in prose, because a second spelling is what ADR-0114's open question #2 was
        // written to prevent — and one was being written in parallel.
        let err = validate_topology(&labels(&[("topology.delonix.io/site", "luanda-1")]))
            .expect_err("`site` under the reserved prefix must be refused");
        assert_eq!(err.number(), TOPOLOGY_CODE);
        // The refusal must name the two keys that DO exist, so whoever typed `site`
        // learns the word to use instead of guessing again.
        let message = err.to_string();
        assert!(message.contains(TOPOLOGY_REGION), "{message}");
        assert!(message.contains(TOPOLOGY_ZONE), "{message}");
    }
}
