//! `kind: Node` — the node's declarative scheduling config (ADR-0101, A6).
//!
//! Placement labels live in `metadata.labels` (k8s-style); taints, schedulability
//! (the cordon flag) and an operator overcommit ratio live in `spec`. The apply writes
//! the SAME `delonix-model::node_meta` record, at the SAME path, that the `node/v1`
//! `SetNode*` RPCs write — so the declarative and the imperative surface share one state
//! (the reason the record type lives in the foundation crate, not here).
//!
//! The apply is a **partial merge**: a dimension the manifest declares replaces what is
//! stored; one it omits is left untouched. So a `kind: Node` that only sets labels does
//! not uncordon a node cordoned over `node/v1`, and vice versa — declarative apply is the
//! source of truth for what it declares and silent about what it omits.

use std::path::PathBuf;

use delonix_model::node_meta::{self, NodeRecord, Overcommit, Taint};
use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};

use super::kinds as k;
use super::manifest::{self, ManifestDoc};

/// `spec` of `kind: Node`. Every field is optional: an omitted field leaves the stored
/// value untouched (partial merge), so declaring one dimension never resets another.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeSpec {
    /// The complete taint set, when present — a full replace. Omit the key to leave the
    /// node's taints as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taints: Option<Vec<TaintSpec>>,
    /// Whether the node accepts new workloads. `false` cordons it (the node then refuses
    /// a new workload create — ADR-0101 §3). Omit to leave schedulability unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedulable: Option<bool>,
    /// A note recorded with a cordon; ignored when `schedulable` is not `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unschedulable_reason: Option<String>,
    /// Operator-declared CPU/memory overcommit ratios. Omit to leave them unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overcommit: Option<OvercommitSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaintSpec {
    pub key: String,
    #[serde(default)]
    pub value: String,
    /// `NoSchedule`, `PreferNoSchedule` or `NoExecute`.
    ///
    /// Published as an `enum` so an editor refuses `NoScheduel` too, not just
    /// `validate_node`'s `node_meta::TAINT_EFFECTS` check at apply; kept in
    /// step with that constant by
    /// `the_published_schema_offers_the_same_taint_effects_as_the_code`.
    #[schemars(extend("enum" = ["NoSchedule", "PreferNoSchedule", "NoExecute"]))]
    pub effect: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OvercommitSpec {
    pub cpu: f64,
    pub memory: f64,
}

/// The spec fields `kind: Node` understands. Shared by the schema and the compared-field
/// table (`stack.rs`), so the two cannot drift. `labels` is metadata, not spec.
pub const NODE_SPEC_FIELDS: &[&str] =
    &["taints", "schedulable", "unschedulableReason", "overcommit"];
/// Every field a node RECORD compares — the spec fields **plus `labels`**, which is
/// metadata and not spec but is compared all the same: a control plane treats a relabel
/// as a desired change, so `NodeRecord::version_fields` emits it and the planner diffs
/// it (`stack plan` prints `labels: {…} → {…}`).
///
/// This was `NODE_SPEC_FIELDS` alone, which describes the SCHEMA. Reusing it here left
/// `labels` out of `stack::compared_fields_table` while the plan compared it anyway, so
/// the table that is supposed to say what converges disagreed with what does. The three
/// lists that have to agree for a Kind — compared, hot, and the record's own
/// `version_fields` — disagreed for `Node` in both directions at once.
pub const RECONCILED_NODE_FIELDS: &[&str] = &[
    "taints",
    "schedulable",
    "unschedulableReason",
    "overcommit",
    "labels",
];

fn dir() -> PathBuf {
    super::util::state_root().join("node")
}

fn path() -> PathBuf {
    node_meta::record_path(&super::util::state_root())
}

/// **ADR-0117 §2.** What this node holds that a label cannot move: the volumes whose
/// bytes are on THIS disk.
///
/// A network-share volume (`nfs`, `cifs`, …) is deliberately excluded — its bytes live
/// somewhere else, so it exerts no gravity here and must not block a relabel. That
/// filter is why this is a measurement and not a volume count.
///
/// Two deliberate details:
///
/// * **No store directory ⇒ `none()`, not `unmeasured()`.** A node that never created a
///   volume genuinely holds none; calling it unmeasured would refuse the first relabel
///   on every fresh node.
/// * **The directory is checked before opening the store**, because
///   `VolumeStore::open` does `create_dir_all`: measuring must not create the very
///   thing it measures (the `VolumeStore` port says the same in its trait doc).
fn local_data() -> node_meta::LocalData {
    let root = super::util::state_root().join("volumes");
    if !root.exists() {
        return node_meta::LocalData::none();
    }
    let Ok(store) = delonix_volume::VolumeStore::open(super::util::state_root()) else {
        return node_meta::LocalData::unmeasured();
    };
    let Ok(owned) = store.list_all() else {
        return node_meta::LocalData::unmeasured();
    };
    node_meta::LocalData {
        volumes: local_only(owned.into_iter().map(|o| (o.volume.name, o.volume.driver))),
        unmeasured: false,
    }
}

/// The filter of [`local_data`], separated from the store so the rule can be tested
/// without a state root on disk: a volume is gravity on THIS node unless its driver
/// mounts a network share, and the names come back sorted so a refusal reads the same
/// way twice.
fn local_only(volumes: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    let mut names: Vec<String> = volumes
        .into_iter()
        .filter(|(_, driver)| !delonix_volume::is_network_driver(driver))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

/// Reads the shared node record. Absent ⇒ default (schedulable); damaged ⇒ error.
///
/// The syscall is here, the judgement is not: what an absent file means, what a damaged
/// one says, and how the record is encoded are `node_meta::decode_read`/`encode`, the
/// same two functions the `node/v1` surface calls. This used to be a second
/// implementation of those three rules and it had already drifted — its damaged-record
/// error named neither the path nor the way out.
pub(crate) fn load() -> Result<NodeRecord> {
    node_meta::decode_read(std::fs::read(path()), &path())
}

/// The labels a Pod's `nodeSelector` is matched against (ADR-0123 D2): the
/// node record's user labels, plus the well-known ones every Kubernetes node
/// carries — `kubernetes.io/os`, `/arch` and `/hostname` — so a selector a
/// Kubernetes manifest already uses (`kubernetes.io/os: linux`) means the same
/// here. A label the operator set wins over a well-known one of the same key.
pub(crate) fn selection_labels() -> Result<std::collections::BTreeMap<String, String>> {
    let record = load()?;
    let mut labels = node_meta::user_labels(&record.metadata.labels);
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    for (k, v) in well_known_labels(std::env::consts::ARCH, hostname.trim()) {
        labels.entry(k).or_insert(v);
    }
    Ok(labels)
}

/// The well-known node labels, with the architecture in Kubernetes' spelling
/// (`amd64`, `arm64`) rather than Rust's (`x86_64`, `aarch64`). PURE.
fn well_known_labels(arch: &str, hostname: &str) -> Vec<(String, String)> {
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let mut out = vec![
        ("kubernetes.io/os".to_string(), "linux".to_string()),
        ("kubernetes.io/arch".to_string(), arch.to_string()),
    ];
    if !hostname.is_empty() {
        out.push(("kubernetes.io/hostname".to_string(), hostname.to_string()));
    }
    out
}

/// What a `nodeSelector` asks for and this node does not have, one entry per
/// key, saying what the node has instead. Empty means it matches. PURE.
pub(crate) fn selector_mismatches(
    selector: &std::collections::BTreeMap<String, String>,
    labels: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    selector
        .iter()
        .filter_map(|(k, want)| match labels.get(k) {
            Some(have) if have == want => None,
            Some(have) => Some(format!("{k}={want} (the node has {k}={have})")),
            None => Some(format!("{k}={want} (the node has no {k})")),
        })
        .collect()
}

fn write(record: &NodeRecord) -> Result<()> {
    std::fs::create_dir_all(dir()).map_err(|e| Error::Invalid(format!("node: {e}")))?;
    delonix_state::write_atomic(&path(), &node_meta::encode(record)?)
        .map_err(|e| Error::Invalid(format!("node: {e}")))
}

/// Refuses a `kind: Node` whole, before anything is written: the taints' closed effect
/// set, and the topology vocabulary of ADR-0115 (`topology.delonix.io/region` and
/// `/zone`). The topology check runs over the manifest's labels AS DECLARED, not over
/// `merged`'s output, so a bad key is refused even where the merge would have dropped it
/// — and it is the SAME `delonix_model::node_meta::validate_topology` the `node/v1`
/// `SetNodeLabels` RPC calls, so the two writers of this one record refuse alike.
fn validate(doc: &ManifestDoc, spec: &NodeSpec) -> Result<()> {
    node_meta::validate_topology(&doc.metadata.labels)?;
    if let Some(taints) = &spec.taints {
        for t in taints {
            if t.key.trim().is_empty() {
                return Err(Error::Invalid("Node: a taint's `key` is required".into()));
            }
            if !node_meta::TAINT_EFFECTS.contains(&t.effect.as_str()) {
                return Err(Error::Invalid(format!(
                    "Node: taint '{}': effect '{}' is not one of NoSchedule, PreferNoSchedule, \
                     NoExecute",
                    t.key, t.effect
                )));
            }
        }
    }
    Ok(())
}

/// Merge the manifest onto the stored record: declared dimensions replace, omitted ones
/// stay. Placement labels (`metadata.labels`) are replaced wholesale, preserving the
/// reconciler's own `delonix.io/*` bookkeeping labels.
fn merged(doc: &ManifestDoc, spec: &NodeSpec, mut record: NodeRecord) -> NodeRecord {
    record.metadata.name = doc.metadata.name.clone();

    // User placement labels = the manifest's metadata.labels (minus any reserved key a
    // caller wrote by mistake); keep the record's own reconciler bookkeeping. The rule
    // lives in the foundation crate because the `node/v1` `SetNodeLabels` RPC applies the
    // SAME one, and when each writer had its own copy they diverged (ADR-0115 §3).
    record.metadata.labels =
        node_meta::replace_user_labels(&record.metadata.labels, &doc.metadata.labels);

    if let Some(taints) = &spec.taints {
        record.spec.taints = taints
            .iter()
            .map(|t| Taint {
                key: t.key.clone(),
                value: t.value.clone(),
                effect: t.effect.clone(),
            })
            .collect();
    }
    if let Some(schedulable) = spec.schedulable {
        record.spec.schedulable = schedulable;
        record.spec.unschedulable_reason = if schedulable {
            String::new()
        } else {
            spec.unschedulable_reason
                .clone()
                .unwrap_or(record.spec.unschedulable_reason)
        };
    } else if let Some(reason) = &spec.unschedulable_reason {
        record.spec.unschedulable_reason = reason.clone();
    }
    if let Some(oc) = spec.overcommit {
        record.spec.overcommit = Some(Overcommit {
            cpu: oc.cpu,
            memory: oc.memory,
        });
    }
    record
}

/// The ADR-0117 refusal for ONE `kind: Node` document, as a value instead of a
/// propagated error — `None` when the write is allowed.
///
/// Why a value: the refusal has to be sayable about a single resource. Returned as an
/// error from [`desired`] it travelled through `stack::desired_of`, which uses `?` on
/// every one of the 28 stack Kinds, and took the whole plan down with it. As an
/// `Option` the planner can mark THIS resource blocked and still plan the other
/// twenty-nine, which is the difference between a plan the operator can act on and a
/// bare error.
///
/// The judgement itself is not made here. It is `node_meta::validate_topology_change`,
/// the one function both writers of the record call (ADR-0117 §1); this only measures
/// the two sides — what is stored, and what this node holds — through the ports this
/// surface already has.
pub(crate) fn topology_refusal(doc: &ManifestDoc) -> Option<Error> {
    let stored = load().ok()?;
    node_meta::validate_topology_change(
        &stored.metadata.labels,
        &doc.metadata.labels,
        &local_data(),
    )
    .err()
}

/// The first ADR-0117 refusal among `docs`, for the apply gate.
///
/// Measured at the APPLY and not read back from the plan, on purpose: a volume can be
/// created between a `stack plan` and the `stack apply` that follows it, and a stale
/// answer would be stale in the one direction that matters — permitting a write the
/// rule now forbids. Re-reading the store costs one `list_all`.
///
/// Carries the rule's OWN error, so the refusal keeps its code (DX-5004) and the remedy
/// the rule wrote. The generic conflict of `stack::refusal` would answer «belongs to
/// another stack or only to the provider», which is not what happened and names no way
/// out; the remedy here is the relocation sequence that makes the write legal.
pub(crate) fn topology_refusal_of(docs: &[ManifestDoc]) -> Option<Error> {
    manifest::of_kind(docs, k::NODE)
        .into_iter()
        .find_map(topology_refusal)
}

pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: NodeSpec = manifest::spec_of(doc)?;
    validate(doc, &spec)?;
    let stored = load()?;
    // ADR-0117 is NOT refused here, deliberately. `stack::desired_of` propagates with
    // `?` across all 28 Kinds, so a refusal at this point aborted the plan for the WHOLE
    // stack: a manifest of thirty resources answered `stack plan` and `stack diff` with
    // one error and no plan at all, and the operator who most needs to read the plan —
    // the one moving a region with data on the disk — was the one who could not. The
    // judgement moved to where it can be said about ONE resource: `topology_refusal`,
    // which `stack::build_plan` attaches as an `Action::Conflict`, exactly as it already
    // does for a VM the provider holds and the local registry does not. `apply_one`
    // below still refuses, and so does the apply gate — see `topology_refusal_of`.
    let record = merged(doc, &spec, stored);
    Ok(super::reconcile::Desired {
        kind: k::NODE.into(),
        name: doc.metadata.name.clone(),
        fields: record.version_fields(),
        converges: true,
        // A node is a singleton, not a stack-owned resource (like an Image): never
        // adopted, never a prune candidate. Its own config, not something a stack owns.
        ownable: false,
    })
}

pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    // Never written (fresh node) ⇒ nothing to reconcile against; the first apply creates.
    if load()? == NodeRecord::default() {
        return Ok(vec![]);
    }
    Ok(vec![current()?])
}

/// `delete nodes <name>`: the scheduling config goes, and the node is back to its
/// defaults. Refused while data on this disk depends on its topology labels.
pub(crate) fn reset() -> Result<()> {
    let labels = load()?.metadata.labels;
    node_meta::validate_topology_change(&labels, &Default::default(), &local_data())?;
    if let Err(e) = std::fs::remove_file(path()) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(Error::Invalid(format!("node: {e}")));
        }
    }
    println!(
        "{}",
        super::po::t("node: scheduling config removed, back to the defaults")
    );
    Ok(())
}

/// This machine as the reconciler reads it. One never configured answers with the
/// defaults, under its host name.
pub(crate) fn current() -> Result<super::reconcile::Actual> {
    let mut record = load()?;
    if record.metadata.name.is_empty() {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        record.metadata.name = host.trim().to_string();
    }
    Ok(super::reconcile::Actual {
        kind: k::NODE.into(),
        name: record.metadata.name.clone(),
        fields: record.version_fields(),
        owner: record
            .metadata
            .labels
            .get(super::reconcile::STACK_LABEL)
            .cloned(),
        last_applied: record
            .metadata
            .annotations
            .get(super::reconcile::LAST_APPLIED)
            .and_then(|raw| super::reconcile::decode_last_applied(raw)),
        protect: record
            .metadata
            .labels
            .contains_key(super::reconcile::PROTECT),
    })
}

fn apply_one(doc: &ManifestDoc) -> Result<()> {
    let spec: NodeSpec = manifest::spec_of(doc)?;
    validate(doc, &spec)?;
    let stored = load()?;
    node_meta::validate_topology_change(
        &stored.metadata.labels,
        &doc.metadata.labels,
        &local_data(),
    )?;
    let mut record = merged(doc, &spec, stored);
    record.stamp();
    write(&record)?;
    println!(
        "{}",
        super::po::tf(
            "node/{name}: scheduling config applied (schedulable={schedulable})",
            &[
                ("name", &doc.metadata.name),
                ("schedulable", &record.spec.schedulable.to_string()),
            ],
        )
    );
    Ok(())
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    for doc in manifest::of_kind(docs, k::NODE) {
        apply_one(doc)?;
    }
    Ok(())
}

pub(crate) fn converge_doc(doc: &ManifestDoc) -> Result<()> {
    apply_one(doc)
}

/// Whether the node record exists, for `stack ls`. A node is a singleton that always
/// exists physically; this reports whether its declarative config has been written.
pub(crate) fn presence_of(_doc: &ManifestDoc) -> (String, String) {
    match load() {
        Ok(record) if record != NodeRecord::default() => (
            "yes".into(),
            super::po::t("scheduling config present").into(),
        ),
        _ => ("no".into(), "-".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::Metadata;
    use super::*;

    /// A selector matches on equal values only, and each miss says what the
    /// node has instead; the well-known labels use Kubernetes' arch spelling.
    #[test]
    fn a_node_selector_matches_by_value_and_says_what_is_missing() {
        let labels: std::collections::BTreeMap<String, String> = well_known_labels("x86_64", "n1")
            .into_iter()
            .chain([("disk".to_string(), "hdd".to_string())])
            .collect();
        assert_eq!(labels["kubernetes.io/arch"], "amd64");
        let sel = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert!(selector_mismatches(
            &sel(&[("kubernetes.io/os", "linux"), ("disk", "hdd")]),
            &labels
        )
        .is_empty());
        let miss = selector_mismatches(&sel(&[("disk", "ssd"), ("gpu", "true")]), &labels);
        assert_eq!(
            miss,
            [
                "disk=ssd (the node has disk=hdd)",
                "gpu=true (the node has no gpu)"
            ]
        );
        assert_eq!(well_known_labels("aarch64", "")[1].1, "arm64");
        assert_eq!(well_known_labels("aarch64", "").len(), 2);
    }

    fn doc(name: &str, labels: &[(&str, &str)]) -> ManifestDoc {
        ManifestDoc {
            api_version: node_meta::API_VERSION.into(),
            kind: k::NODE.into(),
            metadata: Metadata {
                name: name.into(),
                namespace: None,
                labels: labels
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                annotations: Default::default(),
            },
            spec: serde_yaml::Value::Null,
        }
    }

    #[test]
    fn partial_merge_preserves_omitted_dimensions() {
        // A node cordoned (e.g. over node/v1).
        let mut base = NodeRecord::default();
        base.spec.schedulable = false;
        base.spec.unschedulable_reason = "maintenance".into();

        // A manifest that declares only labels must NOT uncordon it.
        let only_labels = NodeSpec::default();
        let out = merged(&doc("n", &[("zone", "lis1")]), &only_labels, base.clone());
        assert!(
            !out.spec.schedulable,
            "declaring only labels must not uncordon"
        );
        assert_eq!(out.spec.unschedulable_reason, "maintenance");
        assert_eq!(
            out.metadata.labels.get("zone").map(String::as_str),
            Some("lis1")
        );

        // A manifest that declares schedulable:true uncordons and clears the reason.
        let uncordon = NodeSpec {
            schedulable: Some(true),
            ..Default::default()
        };
        let out = merged(&doc("n", &[]), &uncordon, base);
        assert!(out.spec.schedulable);
        assert_eq!(out.spec.unschedulable_reason, "");
    }

    #[test]
    fn merge_replaces_user_labels_but_keeps_reconciler_bookkeeping() {
        let mut base = NodeRecord::default();
        base.metadata
            .labels
            .insert("delonix.io/stack".into(), "s".into());
        base.metadata.labels.insert("old".into(), "x".into());
        let out = merged(&doc("n", &[("zone", "lis1")]), &NodeSpec::default(), base);
        assert_eq!(
            out.metadata.labels.get("zone").map(String::as_str),
            Some("lis1")
        );
        assert!(
            !out.metadata.labels.contains_key("old"),
            "user labels are replaced"
        );
        assert_eq!(
            out.metadata
                .labels
                .get("delonix.io/stack")
                .map(String::as_str),
            Some("s"),
            "reconciler bookkeeping is preserved"
        );
    }

    #[test]
    fn validate_rejects_an_unknown_taint_effect() {
        let spec = NodeSpec {
            taints: Some(vec![TaintSpec {
                key: "k".into(),
                value: String::new(),
                effect: "Nope".into(),
            }]),
            ..Default::default()
        };
        assert!(validate(&doc("n", &[]), &spec).is_err());
    }

    /// ADR-0115: the declarative writer refuses the same topology the RPC refuses, and
    /// the refusal carries the dictionary number, not just a sentence.
    #[test]
    fn validate_refuses_an_invalid_topology_label_with_dx_1001() {
        let spec = NodeSpec::default();
        for bad in [
            vec![(node_meta::TOPOLOGY_REGION, "Luanda")],
            vec![(node_meta::TOPOLOGY_REGION, "")],
            vec![(node_meta::TOPOLOGY_ZONE, "lda-1")],
            vec![("topology.delonix.io/regiao", "luanda")],
        ] {
            let err =
                validate(&doc("n", &bad), &spec).expect_err("the manifest must be refused whole");
            assert_eq!(
                err.number(),
                node_meta::TOPOLOGY_CODE,
                "every topology refusal carries DX-1001: {bad:?}"
            );
        }
    }

    #[test]
    fn a_valid_region_and_zone_land_on_the_record_and_survive_the_merge() {
        let spec = NodeSpec::default();
        let d = doc(
            "n",
            &[
                (node_meta::TOPOLOGY_REGION, "luanda"),
                (node_meta::TOPOLOGY_ZONE, "lda-1"),
            ],
        );
        validate(&d, &spec).expect("a region with its zone is a complete declaration");
        let out = merged(&d, &spec, NodeRecord::default());
        assert_eq!(node_meta::region(&out.metadata.labels), Some("luanda"));
        assert_eq!(node_meta::zone(&out.metadata.labels), Some("lda-1"));
    }

    /// The topology prefix is NOT the reconciler's reserved prefix, so `user_labels`
    /// must not filter it away: a control plane has to be able to read the region.
    #[test]
    fn topology_is_not_filtered_as_reconciler_bookkeeping() {
        let d = doc("n", &[(node_meta::TOPOLOGY_REGION, "luanda")]);
        let out = merged(&d, &NodeSpec::default(), NodeRecord::default());
        assert!(
            node_meta::user_labels(&out.metadata.labels).contains_key(node_meta::TOPOLOGY_REGION),
            "the region must stay on the user-facing surface"
        );
    }

    // ---- ADR-0117 §2: which volumes pin this node ----

    fn vols(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, d)| (n.to_string(), d.to_string()))
            .collect()
    }

    #[test]
    fn a_volume_on_a_network_share_does_not_pin_the_node() {
        // Its bytes are on the NAS, not on this disk, so moving this node's region
        // does not strand them — and refusing the relabel would be wrong.
        assert!(local_only(vols(&[("backups", "nfs"), ("archive", "cifs")])).is_empty());
    }

    #[test]
    fn a_local_volume_pins_the_node_and_the_names_come_back_sorted() {
        let got = local_only(vols(&[
            ("zeta", "local"),
            ("alpha", "local"),
            ("shared", "nfs"),
        ]));
        assert_eq!(got, vec!["alpha".to_string(), "zeta".to_string()]);
    }

    #[test]
    fn the_default_driver_counts_as_local() {
        // `driver` defaults to `local` in the record; an empty or unknown driver must
        // NOT be read as a network share, or a damaged record would silently unpin the
        // node and let its region change.
        assert_eq!(local_only(vols(&[("db", "local")])).len(), 1);
        assert_eq!(local_only(vols(&[("db", "")])).len(), 1);
        assert_eq!(local_only(vols(&[("db", "something-new")])).len(), 1);
    }
}
