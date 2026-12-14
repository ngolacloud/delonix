//! `delonix manifest convert --to k8s` — a delonix manifest, as Kubernetes YAML
//! (ADR-0123 D6).
//!
//! Over a FILE, never over what is running: the same document gives the same
//! YAML on every machine, and nothing is contacted. `cluster kube generate` is
//! the other direction of time (from a container that already runs) and stays.
//!
//! Every field of a translated spec has a row in a table below — copied by
//! name, translated into another object, left out with a warning that names it,
//! or refused. A test fails when a field the engine accepts has no row, so a
//! field added later cannot reach the translator without a decision. That is
//! the rule ADR-0123 D3 writes down: nothing is dropped in silence.
//!
//! What a refusal means: NOTHING is printed. A partial manifest that a person
//! pipes into `kubectl apply` is a deploy that is missing a piece nobody saw.
//! Warnings (a field left out on purpose) print and the YAML still comes out.
//!
//! This slice translates `Pod`, `Application`, `Job` and `Volume`; every other
//! Kind is named in a warning as not translated yet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use delonix_model::{Error, Result};

use super::kinds as k;
use super::manifest::ManifestDoc;

/// The label every translated workload selects on.
const APP_LABEL: &str = "app.kubernetes.io/name";
/// The label a `network:` becomes.
const NETWORK_LABEL: &str = "delonix.io/network";

/// Why a field is left out or refused. One variant per sentence, so each
/// sentence is a literal the pt catalog can be checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    NotDesiredState,
    NoPodOrdering,
    NoBurst,
    NamespacePolicy,
    NoDevicePlugin,
    GpuNotACount,
    NodeOnlyOption,
    NoLogDriver,
    PathOnTheNode,
    NoCgroupWeight,
    RestartNotAService,
    RestartNotAJob,
    NoSize,
    NoCsiWebdav,
    InlinePassword,
    NasProvisioning,
    NoAlertPct,
    DriverNotLocal,
    NodeMountOptions,
    PoolClassMustExist,
    ReclaimFollowsClass,
    NetworkIsolation,
    BandwidthUnit,
    NoPorts,
    NetworkShareSize,
    MemoryUnit,
    NotTranslatedYet,
    NoRow,
    ClaimRenamed,
    ClaimNameCollision,
}

impl Why {
    fn text(self) -> &'static str {
        match self {
            Why::NotDesiredState => super::po::t("it is how the CLI waits, not desired state"),
            Why::NoBurst => super::po::t("the Kubernetes bandwidth plugin has no burst"),
            Why::ClaimRenamed => super::po::t(
                "renamed for Kubernetes, where a name takes no `_` or uppercase — the pods that mount it follow",
            ),
            Why::ClaimNameCollision => super::po::t(
                "two volumes become the same Kubernetes name once `_` and uppercase are replaced — rename one",
            ),
            Why::NoPodOrdering => super::po::t(
                "Kubernetes starts pods in no order; a pod that needs another must wait for it itself",
            ),
            Why::NamespacePolicy => super::po::t(
                "the closest Kubernetes notion (ResourceQuota/LimitRange) belongs to a namespace, not to a workload",
            ),
            Why::NoDevicePlugin => super::po::t(
                "a host device reaches a Kubernetes pod through a device plugin, which this file cannot name",
            ),
            Why::GpuNotACount => super::po::t(
                "only a GPU COUNT becomes `nvidia.com/gpu`; `all` or a device list has no Kubernetes spelling",
            ),
            Why::NodeOnlyOption => super::po::t("a runtime option of this engine, with no field in a Kubernetes pod"),
            Why::NoLogDriver => super::po::t("Kubernetes takes container logs from the node, not per container"),
            Why::PathOnTheNode => super::po::t("a path on the node; declare a Secret or a Config in `envFrom` instead"),
            Why::NoCgroupWeight => super::po::t("Kubernetes has no per-container cgroup weight or cpuset"),
            Why::RestartNotAService => super::po::t(
                "a Deployment restarts its pods `Always`; a run-to-completion workload is a `kind: Job`",
            ),
            Why::RestartNotAJob => super::po::t("a Job's pods restart `OnFailure` or `Never`, never `Always`"),
            Why::NoSize => super::po::t("a PersistentVolumeClaim needs a size: set `quota` (or `size` with `pool`)"),
            Why::NoCsiWebdav => super::po::t("no maintained CSI driver mounts WebDAV"),
            Why::InlinePassword => super::po::t(
                "a password written in the manifest would land in the StorageClass; name it with `passwordSecret`",
            ),
            Why::NasProvisioning => super::po::t(
                "creating the export on the NAS is this engine's step before the mount; a cluster gets an export that exists",
            ),
            Why::NoAlertPct => super::po::t("Kubernetes has no usage alert on a claim"),
            Why::DriverNotLocal => super::po::t(
                "a volume driver of this engine; the claim uses the cluster's default StorageClass",
            ),
            Why::NodeMountOptions => super::po::t("a device or mount option on the node, which a claim cannot name"),
            Why::PoolClassMustExist => super::po::t(
                "the pool's driver lives in the node's allowlist, not in this file: a StorageClass with this name must exist in the cluster",
            ),
            Why::ReclaimFollowsClass => super::po::t(
                "the claim's data follows the reclaimPolicy of the StorageClass it lands in, which this file does not create",
            ),
            Why::NetworkIsolation => super::po::t(
                "the pods carry the network as a label; the network's own isolation is not translated",
            ),
            Why::BandwidthUnit => super::po::t("not a `tc` rate this translation reads (e.g. `10mbit`, `1mbps`)"),
            Why::NoPorts => super::po::t("no `expose` and no `containerPort` to give the Service"),
            Why::NetworkShareSize => super::po::t(
                "no size: the claim asks 1Gi, which the NFS/SMB drivers do not enforce",
            ),
            Why::MemoryUnit => {
                super::po::t("not a memory size this engine reads (e.g. `512m`, `1Gi`)")
            }
            Why::NotTranslatedYet => super::po::t("this Kind is not translated to Kubernetes yet"),
            Why::NoRow => super::po::t("a field with no translation row — a bug in the translator, please report it"),
        }
    }
}

/// What happens to one field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dest {
    /// Same name, same value.
    Copy,
    /// Handled by code, into the object or field named. The name is the table's
    /// documentation, read by a person and by no code path.
    #[allow(dead_code)]
    Translated(&'static str),
    /// Left out, with a warning that names the field and the reason.
    Dropped(Why),
    /// The translation stops; nothing is printed.
    Refused(Why),
}

/// Every key of `POD_SPEC_FIELDS`, and where it goes.
const POD_ROWS: &[(&str, Dest)] = &[
    ("containers", Dest::Translated("containers")),
    ("initContainers", Dest::Translated("initContainers")),
    ("volumes", Dest::Translated("volumes")),
    ("restartPolicy", Dest::Translated("restartPolicy")),
    ("hostname", Dest::Copy),
    ("hostAliases", Dest::Copy),
    ("shareProcessNamespace", Dest::Copy),
    ("hostPID", Dest::Copy),
    ("hostIPC", Dest::Copy),
    ("hostUsers", Dest::Copy),
    ("securityContext", Dest::Copy),
    ("network", Dest::Translated("label delonix.io/network")),
    ("expose", Dest::Translated("Service + Ingress")),
    ("networkAlias", Dest::Translated("one Service per alias")),
    ("knows", Dest::Translated("NetworkPolicy (Egress)")),
    (
        "secretFiles",
        Dest::Translated("projected volume at /run/secrets"),
    ),
    (
        "configFiles",
        Dest::Translated("projected volume at /run/config"),
    ),
    (
        "netBps",
        Dest::Translated("kubernetes.io/*-bandwidth annotations"),
    ),
    ("netBurst", Dest::Dropped(Why::NoBurst)),
    ("cgroupParent", Dest::Dropped(Why::NamespacePolicy)),
    ("detach", Dest::Dropped(Why::NotDesiredState)),
    ("terminationGracePeriodSeconds", Dest::Copy),
    ("nodeSelector", Dest::Copy),
    ("tolerations", Dest::Copy),
    ("dependsOn", Dest::Dropped(Why::NoPodOrdering)),
];

/// Every key of `POD_CONTAINER_FIELDS`, and where it goes.
const CONTAINER_ROWS: &[(&str, Dest)] = &[
    ("name", Dest::Copy),
    ("image", Dest::Copy),
    ("command", Dest::Copy),
    ("args", Dest::Copy),
    ("workingDir", Dest::Copy),
    ("ports", Dest::Translated("ports (protocol in upper case)")),
    ("env", Dest::Copy),
    (
        "envFrom",
        Dest::Translated("envFrom (configRef → configMapRef)"),
    ),
    (
        "volumeMounts",
        Dest::Translated("volumeMounts (+ subPath of a share)"),
    ),
    ("resources", Dest::Translated("resources.limits/requests")),
    ("securityContext", Dest::Copy),
    ("tty", Dest::Copy),
    ("gpus", Dest::Translated("resources.limits[nvidia.com/gpu]")),
    ("devices", Dest::Dropped(Why::NoDevicePlugin)),
    ("securityOpt", Dest::Dropped(Why::NodeOnlyOption)),
    ("ulimit", Dest::Dropped(Why::NodeOnlyOption)),
    ("logDriver", Dest::Dropped(Why::NoLogDriver)),
    ("envFile", Dest::Refused(Why::PathOnTheNode)),
    // ADR-0127: the field is Kubernetes' own, with its names and defaults.
    ("readinessProbe", Dest::Copy),
];

/// The keys under a container's `resources` that Kubernetes has.
const RESOURCE_KEYS_COPIED: &[&str] = &["limits", "requests"];

/// Every key of `VOLUME_SPEC_FIELDS`, and where it goes.
const VOLUME_ROWS: &[(&str, Dest)] = &[
    (
        "driver",
        Dest::Translated("default StorageClass when local"),
    ),
    ("device", Dest::Dropped(Why::NodeMountOptions)),
    ("mountOptions", Dest::Dropped(Why::NodeMountOptions)),
    ("options", Dest::Dropped(Why::NodeMountOptions)),
    ("quota", Dest::Translated("resources.requests.storage")),
    ("size", Dest::Translated("resources.requests.storage")),
    ("alertPct", Dest::Dropped(Why::NoAlertPct)),
    (
        "share",
        Dest::Translated("the parent's claim, with subPath in each mount"),
    ),
    ("nfs", Dest::Translated("StorageClass nfs.csi.k8s.io")),
    ("cifs", Dest::Translated("StorageClass smb.csi.k8s.io")),
    ("webdav", Dest::Refused(Why::NoCsiWebdav)),
    ("provision", Dest::Dropped(Why::NasProvisioning)),
    ("pool", Dest::Translated("storageClassName")),
    ("accessModes", Dest::Copy),
    (
        "reclaimPolicy",
        Dest::Translated("StorageClass.reclaimPolicy"),
    ),
];

fn dest(rows: &[(&str, Dest)], key: &str) -> Dest {
    rows.iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d)
        .unwrap_or(Dest::Refused(Why::NoRow))
}

/// One thing the translation says about a field.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Note {
    /// `Kind/name` of the document.
    pub(crate) doc: String,
    /// The field, as a path inside `spec` (`containers[0].devices`).
    pub(crate) field: String,
    pub(crate) text: String,
    pub(crate) refused: bool,
}

/// The result of translating a set of documents.
#[derive(Debug, Default)]
pub(crate) struct Translation {
    pub(crate) docs: Vec<Value>,
    pub(crate) notes: Vec<Note>,
}

impl Translation {
    fn note(&mut self, doc: &str, field: &str, why: Why, refused: bool) {
        self.notes.push(Note {
            doc: doc.to_string(),
            field: field.to_string(),
            text: why.text().to_string(),
            refused,
        });
    }

    fn refused(&self) -> bool {
        self.notes.iter().any(|n| n.refused)
    }
}

/// The CLI verb: validate the file the way `stack apply` would, then print it
/// as Kubernetes YAML.
pub(crate) fn run(path: &Path) -> Result<()> {
    // The same validation as everything else that reads a manifest: an unknown
    // field, a bad reference or an invalid spec refuses here first.
    super::manifest::load(path)?;
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    let docs = super::manifest::raw_docs(&text, &path.display().to_string(), path.parent())?;
    let out = translate(&docs);
    for n in out.notes.iter().filter(|n| !n.refused) {
        super::output::warn(&super::po::tf(
            "{doc}: `{field}` left out — {why}",
            &[("doc", &n.doc), ("field", &n.field), ("why", &n.text)],
        ));
    }
    if out.refused() {
        let lines: Vec<String> = out
            .notes
            .iter()
            .filter(|n| n.refused)
            .map(|n| format!("{}: `{}` — {}", n.doc, n.field, n.text))
            .collect();
        return Err(Error::Invalid(super::po::tf(
            "nothing was printed — these fields have no Kubernetes translation:\n  {lines}",
            &[("lines", &lines.join("\n  "))],
        )));
    }
    print!("{}", to_yaml(&out.docs)?);
    Ok(())
}

/// The documents as one multi-document YAML stream.
pub(crate) fn to_yaml(docs: &[Value]) -> Result<String> {
    let mut out = String::new();
    for d in docs {
        out.push_str("---\n");
        out.push_str(&serde_yaml::to_string(d).map_err(|e| Error::Invalid(format!("yaml: {e}")))?);
    }
    Ok(out)
}

/// What a `Volume` in the same file is, as far as a pod that mounts it needs
/// to know.
#[derive(Debug, Clone)]
struct VolumeInfo {
    /// `share: {from: <parent>}` — the claim is the parent's.
    share_from: Option<String>,
}

/// Translates every document. Pure: no file, no engine.
pub(crate) fn translate(docs: &[ManifestDoc]) -> Translation {
    let mut out = Translation::default();
    let volumes: BTreeMap<String, VolumeInfo> = docs
        .iter()
        .filter(|d| d.kind == k::VOLUME)
        .map(|d| {
            let share_from = d
                .spec
                .get("share")
                .and_then(|s| s.get("from").or_else(|| s.get("storageRef")))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            (d.metadata.name.clone(), VolumeInfo { share_from })
        })
        .collect();
    // Two volumes whose claims would share a name: refused, never merged.
    let mut claims: BTreeMap<String, &str> = BTreeMap::new();
    for d in docs.iter().filter(|d| d.kind == k::VOLUME) {
        let claim = claim_name(&d.metadata.name);
        if claims.insert(claim, &d.metadata.name).is_some() {
            out.note(
                &format!("{}/{}", k::VOLUME, d.metadata.name),
                "metadata.name",
                Why::ClaimNameCollision,
                true,
            );
        }
    }
    let mut classes: BTreeSet<String> = BTreeSet::new();
    for d in docs {
        let spec = to_json(&d.spec);
        match d.kind.as_str() {
            // `replicas` and `strategy` sit beside the `PodSpec` (ADR-0123
            // D2): they are the Deployment's, never the template's.
            x if x == k::POD || x == k::APPLICATION => {
                let replicas = spec.get("replicas").and_then(Value::as_u64).unwrap_or(1);
                let strategy = spec.get("strategy").cloned();
                let mut pod = spec.clone();
                if let Some(m) = pod.as_object_mut() {
                    m.remove("replicas");
                    m.remove("strategy");
                }
                workload(&mut out, d, &pod, replicas, &volumes, Shape::Deployment);
                if let Some(st) = strategy {
                    let dep = out.docs.iter_mut().find(|o| {
                        o["kind"] == "Deployment"
                            && o["metadata"]["name"] == d.metadata.name.as_str()
                    });
                    if let Some(spec) = dep
                        .and_then(|o| o.get_mut("spec"))
                        .and_then(Value::as_object_mut)
                    {
                        spec.insert("strategy".into(), st);
                    }
                }
            }
            x if x == k::JOB => workload(&mut out, d, &spec, 0, &volumes, Shape::Job),
            x if x == k::VOLUME => volume(&mut out, d, &spec, &mut classes),
            other => {
                let id = format!("{other}/{}", d.metadata.name);
                out.note(&id, "kind", Why::NotTranslatedYet, false);
            }
        }
    }
    out
}

fn to_json(v: &serde_yaml::Value) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Deployment,
    Job,
}

/// `metadata` of an object this translation emits for document `d`.
fn meta(d: &ManifestDoc, name: &str, labels: Option<&Map<String, Value>>) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), json!(name));
    if let Some(ns) = &d.metadata.namespace {
        m.insert("namespace".into(), json!(ns));
    }
    if let Some(l) = labels {
        m.insert("labels".into(), Value::Object(l.clone()));
    }
    Value::Object(m)
}

/// `Pod`, `Application` and `Job`: the workload, and the objects its fields
/// become.
fn workload(
    out: &mut Translation,
    d: &ManifestDoc,
    spec: &Value,
    replicas: u64,
    volumes: &BTreeMap<String, VolumeInfo>,
    shape: Shape,
) {
    let name = d.metadata.name.as_str();
    let id = format!("{}/{name}", d.kind);
    let empty = Map::new();
    let spec = spec.as_object().unwrap_or(&empty);

    let mut labels: Map<String, Value> = d
        .metadata
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    labels.insert(APP_LABEL.into(), json!(name));
    let mut annotations = Map::new();
    let mut pod = Map::new();
    let mut extra: Vec<Value> = Vec::new();

    for (key, val) in spec {
        match dest(POD_ROWS, key) {
            Dest::Copy => {
                pod.insert(key.clone(), val.clone());
            }
            Dest::Dropped(why) => out.note(&id, key, why, false),
            Dest::Refused(why) => out.note(&id, key, why, true),
            Dest::Translated(_) => {}
        }
    }

    // restartPolicy: the one field whose meaning decides the object.
    let restart = spec.get("restartPolicy").and_then(Value::as_str);
    let restart = match shape {
        Shape::Deployment => match restart {
            None | Some("Always") | Some("always") => "Always",
            Some(_) => {
                out.note(&id, "restartPolicy", Why::RestartNotAService, true);
                "Always"
            }
        },
        Shape::Job => match restart {
            None | Some("OnFailure") | Some("on-failure") => "OnFailure",
            Some("Never") | Some("no") => "Never",
            Some(_) => {
                out.note(&id, "restartPolicy", Why::RestartNotAJob, true);
                "Never"
            }
        },
    };
    pod.insert("restartPolicy".into(), json!(restart));

    // volumes first: a mount of a share needs the subPath the volume decides.
    let mut sub_paths: BTreeMap<String, String> = BTreeMap::new();
    let mut pod_volumes: Vec<Value> = Vec::new();
    for (i, v) in spec
        .get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(v) = v.as_object() else { continue };
        let vname = v.get("name").and_then(Value::as_str).unwrap_or_default();
        let mut o = Map::new();
        for (key, val) in v {
            match key.as_str() {
                "name" | "hostPath" | "emptyDir" => {
                    o.insert(key.clone(), val.clone());
                }
                "persistentVolumeClaim" => {
                    let mut pvc = val.clone();
                    if let Some(c) = pvc.get("claimName").and_then(Value::as_str) {
                        pvc["claimName"] = json!(claim_name(c));
                    }
                    o.insert(key.clone(), pvc);
                }
                "source" => {
                    let src = val.as_str().unwrap_or_default();
                    let claim = match volumes.get(src).and_then(|i| i.share_from.clone()) {
                        Some(parent) => {
                            sub_paths.insert(vname.to_string(), src.to_string());
                            parent
                        }
                        None => src.to_string(),
                    };
                    o.insert(
                        "persistentVolumeClaim".into(),
                        json!({ "claimName": claim_name(&claim) }),
                    );
                }
                other => out.note(&id, &format!("volumes[{i}].{other}"), Why::NoRow, true),
            }
        }
        pod_volumes.push(Value::Object(o));
    }

    let secret_files = spec.get("secretFiles").and_then(Value::as_bool) == Some(true);
    let config_files = spec.get("configFiles").and_then(Value::as_bool) == Some(true);

    let mut ports: BTreeSet<u64> = BTreeSet::new();
    // `initContainers` go through the same per-field translation as
    // `containers` (ADR-0123 D2); only a service container's ports reach the
    // Service.
    for group in ["initContainers", "containers"] {
        let serving = group == "containers";
        let mut containers: Vec<Value> = Vec::new();
        let list = spec.get(group).and_then(Value::as_array);
        let count = list.map_or(0, Vec::len);
        for (i, c) in list.into_iter().flatten().enumerate() {
            let Some(c) = c.as_object() else { continue };
            let at = |f: &str| format!("{group}[{i}].{f}");
            let mut o = Map::new();
            let mut secrets: Vec<String> = Vec::new();
            let mut configs: Vec<String> = Vec::new();
            for (key, val) in c {
                match dest(CONTAINER_ROWS, key) {
                    Dest::Copy => {
                        o.insert(key.clone(), val.clone());
                    }
                    Dest::Dropped(why) => out.note(&id, &at(key), why, false),
                    Dest::Refused(why) => out.note(&id, &at(key), why, true),
                    Dest::Translated(_) => match key.as_str() {
                        // The engine reads `tcp` as well as `TCP`; Kubernetes only the
                        // upper case.
                        "ports" => {
                            let mut list = Vec::new();
                            for p in val.as_array().into_iter().flatten() {
                                let mut p = p.as_object().cloned().unwrap_or_default();
                                if let Some(proto) = p.get("protocol").and_then(Value::as_str) {
                                    let up = proto.to_ascii_uppercase();
                                    p.insert("protocol".into(), json!(up));
                                }
                                list.push(Value::Object(p));
                            }
                            o.insert("ports".into(), Value::Array(list));
                        }
                        "envFrom" => {
                            let mut list = Vec::new();
                            for e in val.as_array().into_iter().flatten() {
                                let mut e = e.as_object().cloned().unwrap_or_default();
                                if let Some(r) = e.remove("configRef") {
                                    e.insert("configMapRef".into(), r);
                                }
                                for (kind, into) in
                                    [("secretRef", &mut secrets), ("configMapRef", &mut configs)]
                                {
                                    if let Some(n) = e
                                        .get(kind)
                                        .and_then(|r| r.get("name"))
                                        .and_then(Value::as_str)
                                    {
                                        into.push(n.to_string());
                                    }
                                }
                                list.push(Value::Object(e));
                            }
                            o.insert("envFrom".into(), Value::Array(list));
                        }
                        "volumeMounts" => {
                            let mut list = Vec::new();
                            for m in val.as_array().into_iter().flatten() {
                                let mut m = m.as_object().cloned().unwrap_or_default();
                                let mname =
                                    m.get("name").and_then(Value::as_str).unwrap_or_default();
                                if let Some(sp) = sub_paths.get(mname) {
                                    m.insert("subPath".into(), json!(sp));
                                }
                                list.push(Value::Object(m));
                            }
                            o.insert("volumeMounts".into(), Value::Array(list));
                        }
                        "resources" => {
                            let mut r = Map::new();
                            for (rk, rv) in val.as_object().into_iter().flatten() {
                                if RESOURCE_KEYS_COPIED.contains(&rk.as_str()) {
                                    let mut list = rv.as_object().cloned().unwrap_or_default();
                                    // `memory: 512m` is 512 MiB here and half a byte in
                                    // Kubernetes: the engine reads every suffix as binary
                                    // and case-blind, so the value is re-spelled in the
                                    // binary unit Kubernetes reads the same way.
                                    if let Some(m) = list.get("memory").cloned() {
                                        let text = m
                                            .as_str()
                                            .map(str::to_string)
                                            .unwrap_or_else(|| m.to_string());
                                        match delonix_linux::try_mem_bytes(&text) {
                                            Some(b) => {
                                                list.insert(
                                                    "memory".into(),
                                                    json!(binary_quantity(b)),
                                                );
                                            }
                                            None => out.note(
                                                &id,
                                                &at(&format!("resources.{rk}.memory")),
                                                Why::MemoryUnit,
                                                true,
                                            ),
                                        }
                                    }
                                    r.insert(rk.clone(), Value::Object(list));
                                } else {
                                    out.note(
                                        &id,
                                        &at(&format!("resources.{rk}")),
                                        Why::NoCgroupWeight,
                                        false,
                                    );
                                }
                            }
                            merge_resources(&mut o, r);
                        }
                        "gpus" => match gpu_count(val) {
                            Some(n) => {
                                let mut limits = Map::new();
                                limits.insert("nvidia.com/gpu".into(), json!(n));
                                let mut r = Map::new();
                                r.insert("limits".into(), Value::Object(limits));
                                merge_resources(&mut o, r);
                            }
                            None => out.note(&id, &at("gpus"), Why::GpuNotACount, false),
                        },
                        _ => out.note(&id, &at(key), Why::NoRow, true),
                    },
                }
            }
            if !o.contains_key("name") {
                let n = match (serving, count) {
                    (true, 1) => name.to_string(),
                    (true, _) => format!("{name}-{i}"),
                    (false, _) => format!("{name}-init{i}"),
                };
                o.insert("name".into(), json!(n));
            }
            for p in o
                .get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|_| serving)
            {
                if let Some(n) = p.get("containerPort").and_then(Value::as_u64) {
                    ports.insert(n);
                }
            }
            // secretFiles/configFiles: the engine writes every key of the Secrets
            // (Configs) this container names in `envFrom` as one file per key,
            // flat, under /run/secrets (/run/config). A projected volume of the same
            // Secrets, mounted there read-only, is that layout.
            let cname = o
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_string();
            for (on, names, src, path, suffix) in [
                (secret_files, &secrets, "secret", "/run/secrets", "secrets"),
                (config_files, &configs, "configMap", "/run/config", "config"),
            ] {
                if !on || names.is_empty() {
                    continue;
                }
                let vol = format!("{cname}-{suffix}");
                let sources: Vec<Value> = names
                    .iter()
                    .map(|n| json!({ src: { "name": n } }))
                    .collect();
                pod_volumes.push(json!({ "name": vol, "projected": { "sources": sources } }));
                let mounts = o
                    .entry("volumeMounts")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(a) = mounts.as_array_mut() {
                    a.push(json!({ "name": vol, "mountPath": path, "readOnly": true }));
                }
            }
            containers.push(Value::Object(o));
        }
        if serving || !containers.is_empty() {
            pod.insert(group.into(), Value::Array(containers));
        }
    }
    if !pod_volumes.is_empty() {
        pod.insert("volumes".into(), Value::Array(pod_volumes));
    }

    if let Some(net) = spec
        .get("network")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
    {
        labels.insert(NETWORK_LABEL.into(), json!(net));
        if net != "default" && net != "ingress" {
            out.note(&id, "network", Why::NetworkIsolation, false);
        }
    }

    if let Some(rate) = spec.get("netBps").and_then(Value::as_str) {
        match bandwidth(rate) {
            Some(q) => {
                annotations.insert("kubernetes.io/ingress-bandwidth".into(), json!(q));
                annotations.insert("kubernetes.io/egress-bandwidth".into(), json!(q));
            }
            None => out.note(&id, "netBps", Why::BandwidthUnit, false),
        }
    }

    let selector = json!({ APP_LABEL: name });
    let mut tmeta = Map::new();
    tmeta.insert("labels".into(), Value::Object(labels.clone()));
    if !annotations.is_empty() {
        tmeta.insert("annotations".into(), Value::Object(annotations));
    }
    let template = json!({ "metadata": tmeta, "spec": pod });

    let main = match shape {
        Shape::Deployment => json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": meta(d, name, Some(&labels)),
            "spec": {
                "replicas": replicas,
                "selector": { "matchLabels": selector },
                "template": template,
            },
        }),
        Shape::Job => json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": meta(d, name, Some(&labels)),
            "spec": { "template": template },
        }),
    };
    out.docs.push(main);

    // expose → a Service and an Ingress on that port.
    let expose = spec.get("expose").and_then(Value::as_u64);
    if let Some(port) = expose {
        ports.insert(port);
        extra.push(service(d, name, &selector, &[port]));
        extra.push(json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "Ingress",
            "metadata": meta(d, name, None),
            "spec": { "rules": [{ "http": { "paths": [{
                "path": "/",
                "pathType": "Prefix",
                "backend": { "service": { "name": name, "port": { "number": port } } },
            }]}}]},
        }));
    }

    // networkAlias → one Service per alias: a Service has one name.
    let aliases: Vec<&str> = spec
        .get("networkAlias")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !aliases.is_empty() {
        if ports.is_empty() {
            out.note(&id, "networkAlias", Why::NoPorts, false);
        } else {
            let p: Vec<u64> = ports.iter().copied().collect();
            for a in aliases.iter().filter(|a| **a != name || expose.is_none()) {
                extra.push(service(d, a, &selector, &p));
            }
        }
    }

    // knows → an Egress NetworkPolicy. `knows: []` resolves nothing on this
    // engine, so it becomes a policy with no egress rule at all.
    if let Some(known) = spec.get("knows").and_then(Value::as_array) {
        let mut egress: Vec<Value> = Vec::new();
        let peers: Vec<Value> = known
            .iter()
            .filter_map(Value::as_str)
            .map(|n| json!({ "podSelector": { "matchLabels": { APP_LABEL: n } } }))
            .collect();
        if !peers.is_empty() {
            egress.push(json!({ "to": peers }));
            egress.push(json!({ "ports": [
                { "protocol": "UDP", "port": 53 },
                { "protocol": "TCP", "port": 53 },
            ]}));
        }
        extra.push(json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": meta(d, &format!("{name}-knows"), None),
            "spec": {
                "podSelector": { "matchLabels": selector },
                "policyTypes": ["Egress"],
                "egress": egress,
            },
        }));
    }
    out.docs.extend(extra);
}

fn service(d: &ManifestDoc, name: &str, selector: &Value, ports: &[u64]) -> Value {
    let ports: Vec<Value> = ports
        .iter()
        .map(|p| json!({ "name": format!("p{p}"), "port": p, "targetPort": p }))
        .collect();
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": meta(d, name, None),
        "spec": { "selector": selector, "ports": ports },
    })
}

/// Merges `limits`/`requests` into a container's `resources`.
fn merge_resources(c: &mut Map<String, Value>, add: Map<String, Value>) {
    let r = c
        .entry("resources")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(r) = r.as_object_mut() else { return };
    for (k, v) in add {
        match (r.get_mut(&k), v) {
            (Some(Value::Object(have)), Value::Object(new)) => have.extend(new),
            (_, v) => {
                r.insert(k, v);
            }
        }
    }
}

/// `gpus: 2` / `gpus: "2"` → 2. `all` and device lists have no count.
fn gpu_count(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|n| *n > 0)
}

/// A `tc` rate (`10mbit`, `1mbps`) as the bandwidth plugin's quantity (bits
/// per second, `10M`). `bps` suffixes are BYTES in `tc`, so they are × 8.
fn bandwidth(rate: &str) -> Option<String> {
    let s = rate.trim().to_ascii_lowercase();
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    let n: u64 = digits.parse().ok()?;
    let unit = &s[digits.len()..];
    let (mult, suffix) = match unit {
        "bit" => (1, ""),
        "kbit" => (1, "k"),
        "mbit" => (1, "M"),
        "gbit" => (1, "G"),
        "bps" => (8, ""),
        "kbps" => (8, "k"),
        "mbps" => (8, "M"),
        "gbps" => (8, "G"),
        _ => return None,
    };
    Some(format!("{}{suffix}", n * mult))
}

/// A size this engine reads (`10G`, `512m`: binary suffixes) as a Kubernetes
/// quantity, in the largest binary unit that divides it.
fn quantity(size: &str) -> Option<String> {
    delonix_volume::parse_size_bytes(size).map(binary_quantity)
}

/// Bytes as a Kubernetes quantity, in the largest binary unit that divides them.
fn binary_quantity(bytes: u64) -> String {
    for (unit, n) in [
        ("Ti", 1u64 << 40),
        ("Gi", 1 << 30),
        ("Mi", 1 << 20),
        ("Ki", 1 << 10),
    ] {
        if bytes.is_multiple_of(n) {
            return format!("{}{unit}", bytes / n);
        }
    }
    bytes.to_string()
}

/// The claim a `kind: Volume` becomes, by a name Kubernetes accepts.
///
/// A compose volume lowers to `<project>_<key>` (ADR-0127): the name `compose up`
/// gives it, so both paths reach the same data. Kubernetes refuses `_` (and
/// uppercase) in an object name, so the claim takes the DNS-1123 form of it; a
/// name that is already valid is kept as written. The PVC and every
/// `claimName` that mounts it go through this one function.
fn claim_name(name: &str) -> String {
    let valid = !name.is_empty()
        && name.len() <= 253
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.ends_with(|c: char| c.is_ascii_alphanumeric());
    if valid {
        name.to_string()
    } else {
        dns_label(name)
    }
}

/// A DNS-1123 name from free text (a server, a share path).
fn dns_label(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// `Volume`: a PersistentVolumeClaim, and the StorageClass its backing needs.
fn volume(out: &mut Translation, d: &ManifestDoc, spec: &Value, classes: &mut BTreeSet<String>) {
    let name = d.metadata.name.as_str();
    let id = format!("{}/{name}", d.kind);
    let empty = Map::new();
    let spec = spec.as_object().unwrap_or(&empty);
    for key in spec.keys() {
        match dest(VOLUME_ROWS, key) {
            Dest::Dropped(why) => out.note(&id, key, why, false),
            Dest::Refused(why) => out.note(&id, key, why, true),
            Dest::Copy | Dest::Translated(_) => {}
        }
    }
    // A share has no claim of its own: its consumers mount the parent's.
    if spec.contains_key("share") {
        return;
    }
    if let Some(driver) = spec.get("driver").and_then(Value::as_str) {
        if driver != "local" {
            out.note(&id, "driver", Why::DriverNotLocal, false);
        }
    }

    let mut class: Option<String> = None;
    let mut access = "ReadWriteOnce";
    let mut network_share = false;
    let reclaim = spec
        .get("reclaimPolicy")
        .and_then(Value::as_str)
        .unwrap_or("Retain");
    for (block, provisioner) in [("nfs", "nfs.csi.k8s.io"), ("cifs", "smb.csi.k8s.io")] {
        let Some(b) = spec.get(block).and_then(Value::as_object) else {
            continue;
        };
        network_share = true;
        let server = b.get("server").and_then(Value::as_str).unwrap_or_default();
        let share = b.get("share").and_then(Value::as_str).unwrap_or_default();
        access = if b.get("readOnly").and_then(Value::as_bool) == Some(true) {
            "ReadOnlyMany"
        } else {
            "ReadWriteMany"
        };
        if b.contains_key("password") {
            out.note(&id, &format!("{block}.password"), Why::InlinePassword, true);
        }
        // The policy is the class's, so two volumes on one export that differ
        // in it need two classes.
        let cname = match reclaim {
            "Retain" => dns_label(&format!("{block}-{server}-{share}")),
            other => dns_label(&format!("{block}-{server}-{share}-{other}")),
        };
        let mut params = Map::new();
        if block == "nfs" {
            params.insert("server".into(), json!(server));
            params.insert("share".into(), json!(share));
        } else {
            let share = share.trim_start_matches('/');
            params.insert("source".into(), json!(format!("//{server}/{share}")));
            if let Some(sec) = b.get("passwordSecret").and_then(Value::as_str) {
                let ns = d.metadata.namespace.as_deref().unwrap_or("default");
                for p in ["provisioner", "node-stage"] {
                    params.insert(format!("csi.storage.k8s.io/{p}-secret-name"), json!(sec));
                    params.insert(
                        format!("csi.storage.k8s.io/{p}-secret-namespace"),
                        json!(ns),
                    );
                }
            }
        }
        if classes.insert(cname.clone()) {
            let mut sc = json!({
                "apiVersion": "storage.k8s.io/v1",
                "kind": "StorageClass",
                "metadata": { "name": cname },
                "provisioner": provisioner,
                "parameters": params,
                "reclaimPolicy": reclaim,
                "volumeBindingMode": "Immediate",
            });
            if let Some(opts) = b.get("mountOptions").and_then(Value::as_str) {
                let list: Vec<&str> = opts
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                sc["mountOptions"] = json!(list);
            }
            out.docs.push(sc);
        }
        class = Some(cname);
    }
    if let Some(pool) = spec.get("pool").and_then(Value::as_str) {
        out.note(&id, "pool", Why::PoolClassMustExist, false);
        class = Some(pool.to_string());
    }
    if !network_share && spec.contains_key("reclaimPolicy") {
        out.note(&id, "reclaimPolicy", Why::ReclaimFollowsClass, false);
    }

    let size = spec
        .get("quota")
        .or_else(|| spec.get("size"))
        .and_then(Value::as_str)
        .and_then(quantity);
    let size = match size {
        Some(s) => s,
        None if network_share => {
            out.note(&id, "quota", Why::NetworkShareSize, false);
            "1Gi".to_string()
        }
        None => {
            out.note(&id, "quota", Why::NoSize, true);
            return;
        }
    };
    let written: Vec<Value> = spec
        .get("accessModes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let modes = if written.is_empty() {
        vec![json!(access)]
    } else {
        written
    };
    let mut pvc_spec = json!({
        "accessModes": modes,
        "resources": { "requests": { "storage": size } },
    });
    if let Some(c) = class {
        pvc_spec["storageClassName"] = json!(c);
    }
    let claim = claim_name(name);
    if claim != name {
        out.note(&id, "metadata.name", Why::ClaimRenamed, false);
    }
    out.docs.push(json!({
        "apiVersion": "v1",
        "kind": "PersistentVolumeClaim",
        "metadata": meta(d, &claim, None),
        "spec": pvc_spec,
    }));
}

/// ADR-0123 D6's round-trip gate over `examples/`.
#[cfg(test)]
#[path = "k8s_convert_gate.rs"]
mod gate;

#[cfg(test)]
mod tests {
    use super::*;
    use delonix_compute::pod::{POD_CONTAINER_FIELDS, POD_SPEC_FIELDS};

    fn docs(yaml: &str) -> Vec<ManifestDoc> {
        super::super::manifest::raw_docs(yaml, "test", None).unwrap()
    }

    fn find<'a>(t: &'a Translation, kind: &str, name: &str) -> &'a Value {
        t.docs
            .iter()
            .find(|d| d["kind"] == kind && d["metadata"]["name"] == name)
            .unwrap_or_else(|| panic!("no {kind}/{name} in {:#?}", t.docs))
    }

    /// The parity the module doc promises: every field the engine accepts has
    /// a row, and no row names a field the engine does not accept.
    #[test]
    fn every_accepted_field_has_exactly_one_row() {
        for (rows, fields, what) in [
            (POD_ROWS, POD_SPEC_FIELDS, "PodSpec"),
            (CONTAINER_ROWS, POD_CONTAINER_FIELDS, "container"),
            (
                VOLUME_ROWS,
                super::super::volume::VOLUME_SPEC_FIELDS,
                "VolumeSpec",
            ),
        ] {
            let have: BTreeSet<&str> = rows.iter().map(|(k, _)| *k).collect();
            let want: BTreeSet<&str> = fields.iter().copied().collect();
            assert_eq!(have.len(), rows.len(), "{what}: a field has two rows");
            assert_eq!(
                have, want,
                "{what}: the rows and the accepted fields differ"
            );
        }
    }

    #[test]
    fn a_pod_is_a_deployment_selected_by_its_name() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\n\
             metadata: { name: web, namespace: shop, labels: { tier: front } }\n\
             spec:\n  hostname: web\n  containers:\n  - { name: app, image: nginx, ports: [{ containerPort: 80, protocol: tcp }] }\n",
        ));
        assert!(t.notes.is_empty(), "{:?}", t.notes);
        let dep = find(&t, "Deployment", "web");
        assert_eq!(dep["apiVersion"], "apps/v1");
        assert_eq!(dep["metadata"]["namespace"], "shop");
        assert_eq!(dep["spec"]["replicas"], 1);
        assert_eq!(dep["spec"]["selector"]["matchLabels"][APP_LABEL], "web");
        let tpl = &dep["spec"]["template"];
        assert_eq!(tpl["metadata"]["labels"]["tier"], "front");
        assert_eq!(tpl["spec"]["restartPolicy"], "Always");
        assert_eq!(tpl["spec"]["hostname"], "web");
        assert_eq!(tpl["spec"]["containers"][0]["image"], "nginx");
        assert_eq!(tpl["spec"]["containers"][0]["ports"][0]["protocol"], "TCP");
    }

    /// `replicas` on a Pod is the Deployment's, and the grace period is the
    /// template's (ADR-0123 D2).
    #[test]
    fn a_pod_carries_its_replicas_and_its_grace_period() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: api }\n\
             spec: { replicas: 3, terminationGracePeriodSeconds: 45, containers: [{ image: api:1 }] }\n",
        ));
        assert!(
            t.notes.is_empty(),
            "{:?}",
            t.notes.iter().map(|n| &n.field).collect::<Vec<_>>()
        );
        let dep = find(&t, "Deployment", "api");
        assert_eq!(dep["spec"]["replicas"], 3);
        let tpl = &dep["spec"]["template"]["spec"];
        assert!(tpl.get("replicas").is_none());
        assert_eq!(tpl["terminationGracePeriodSeconds"], 45);
    }

    /// `initContainers` are translated like `containers`, keep their order,
    /// and their ports never reach the Service.
    #[test]
    fn init_containers_are_translated_like_containers() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: api }\n\
             spec:\n  initContainers:\n  - { name: migrate, image: m:1, resources: { limits: { memory: 64m } } }\n  \
             - { image: w:1, ports: [{ containerPort: 9000 }] }\n  \
             networkAlias: [db]\n  containers: [{ image: api:1, ports: [{ containerPort: 5432 }] }]\n",
        ));
        assert!(
            t.notes.is_empty(),
            "{:?}",
            t.notes.iter().map(|n| &n.field).collect::<Vec<_>>()
        );
        let tpl = &find(&t, "Deployment", "api")["spec"]["template"]["spec"];
        assert_eq!(tpl["initContainers"][0]["name"], "migrate");
        assert_eq!(
            tpl["initContainers"][0]["resources"]["limits"]["memory"],
            "64Mi"
        );
        assert_eq!(tpl["initContainers"][1]["name"], "api-init1");
        assert_eq!(tpl["containers"][0]["name"], "api");
        let svc = find(&t, "Service", "db");
        let svc_ports = svc["spec"]["ports"].as_array().unwrap();
        assert_eq!(svc_ports.len(), 1, "{svc_ports:?}");
        assert_eq!(svc_ports[0]["port"], 5432);
    }

    /// `accessModes` is the claim's as written; `reclaimPolicy` is the class's,
    /// so a `Delete` on an export gets its own class, and on a pool it is a
    /// warning that the class decides.
    #[test]
    fn access_modes_and_reclaim_policy_land_where_kubernetes_reads_them() {
        let t = translate(&docs(
            "apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: a }\n\
             spec: { nfs: { server: nas, share: /x }, accessModes: [ReadOnlyMany], reclaimPolicy: Delete }\n\
             ---\napiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: b }\n\
             spec: { nfs: { server: nas, share: /x }, quota: 1G }\n\
             ---\napiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: c }\n\
             spec: { pool: fast, size: 1G, reclaimPolicy: Delete }\n",
        ));
        let a = find(&t, "PersistentVolumeClaim", "a");
        assert_eq!(a["spec"]["accessModes"], json!(["ReadOnlyMany"]));
        let b = find(&t, "PersistentVolumeClaim", "b");
        assert_eq!(b["spec"]["accessModes"], json!(["ReadWriteMany"]));
        let (ca, cb) = (
            &a["spec"]["storageClassName"],
            &b["spec"]["storageClassName"],
        );
        assert_ne!(ca, cb, "a Delete class is not the Retain one");
        assert_eq!(
            find(&t, "StorageClass", ca.as_str().unwrap())["reclaimPolicy"],
            "Delete"
        );
        assert_eq!(
            find(&t, "StorageClass", cb.as_str().unwrap())["reclaimPolicy"],
            "Retain"
        );
        assert!(t
            .notes
            .iter()
            .any(|n| n.doc == "Volume/c" && n.field == "reclaimPolicy" && !n.refused));
        assert!(!t
            .notes
            .iter()
            .any(|n| n.doc == "Volume/a" && n.field == "reclaimPolicy"));
    }

    /// `strategy` is the Deployment's; `nodeSelector` and `tolerations` are
    /// the template's, as written.
    #[test]
    fn strategy_and_placement_land_where_kubernetes_reads_them() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: api }\n\
             spec:\n  replicas: 4\n  strategy: { type: RollingUpdate, rollingUpdate: { maxUnavailable: 2 } }\n  \
             nodeSelector: { disk: ssd }\n  tolerations: [{ key: gpu, operator: Exists, effect: NoSchedule }]\n  \
             containers: [{ image: api:1 }]\n",
        ));
        assert!(
            t.notes.is_empty(),
            "{:?}",
            t.notes.iter().map(|n| &n.field).collect::<Vec<_>>()
        );
        let dep = find(&t, "Deployment", "api");
        assert_eq!(
            dep["spec"]["strategy"]["rollingUpdate"]["maxUnavailable"],
            2
        );
        let tpl = &dep["spec"]["template"]["spec"];
        assert!(tpl.get("strategy").is_none());
        assert_eq!(tpl["nodeSelector"]["disk"], "ssd");
        assert_eq!(tpl["tolerations"][0]["key"], "gpu");
    }

    #[test]
    fn an_application_keeps_its_replicas() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Application\nmetadata: { name: api }\n\
             spec: { replicas: 3, containers: [{ image: api:1 }] }\n",
        ));
        let dep = find(&t, "Deployment", "api");
        assert_eq!(dep["spec"]["replicas"], 3);
        assert!(dep["spec"]["template"]["spec"].get("replicas").is_none());
        // A nameless container gets the workload's name: Kubernetes requires one.
        assert_eq!(
            dep["spec"]["template"]["spec"]["containers"][0]["name"],
            "api"
        );
    }

    #[test]
    fn a_pod_that_does_not_restart_is_refused_towards_a_job() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: once }\n\
             spec: { restartPolicy: Never, containers: [{ image: a }] }\n",
        ));
        assert!(t.refused());
        let n = t.notes.iter().find(|n| n.refused).unwrap();
        assert_eq!(n.field, "restartPolicy");
        assert!(n.text.contains("kind: Job"), "{}", n.text);
    }

    #[test]
    fn a_job_is_a_batch_job_that_retries_on_failure() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Job\nmetadata: { name: migrate }\n\
             spec: { containers: [{ image: flyway }] }\n",
        ));
        let job = find(&t, "Job", "migrate");
        assert_eq!(job["apiVersion"], "batch/v1");
        assert_eq!(
            job["spec"]["template"]["spec"]["restartPolicy"],
            "OnFailure"
        );
        let never = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Job\nmetadata: { name: m }\n\
             spec: { restartPolicy: no, containers: [{ image: f }] }\n",
        ));
        assert_eq!(
            find(&never, "Job", "m")["spec"]["template"]["spec"]["restartPolicy"],
            "Never"
        );
    }

    #[test]
    fn expose_alias_and_knows_become_service_ingress_and_policy() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: web }\n\
             spec:\n  expose: 8000\n  networkAlias: [www]\n  knows: [db]\n  containers: [{ image: w }]\n",
        ));
        let svc = find(&t, "Service", "web");
        assert_eq!(svc["spec"]["ports"][0]["port"], 8000);
        assert_eq!(svc["spec"]["selector"][APP_LABEL], "web");
        let ing = find(&t, "Ingress", "web");
        assert_eq!(
            ing["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["port"]["number"],
            8000
        );
        assert_eq!(find(&t, "Service", "www")["spec"]["ports"][0]["port"], 8000);
        let np = find(&t, "NetworkPolicy", "web-knows");
        assert_eq!(np["spec"]["policyTypes"][0], "Egress");
        assert_eq!(
            np["spec"]["egress"][0]["to"][0]["podSelector"]["matchLabels"][APP_LABEL],
            "db"
        );
    }

    #[test]
    fn knows_nothing_is_a_policy_with_no_egress() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: w }\n\
             spec: { knows: [], containers: [{ image: w }] }\n",
        ));
        let np = find(&t, "NetworkPolicy", "w-knows");
        assert_eq!(np["spec"]["egress"], json!([]));
    }

    #[test]
    fn dropped_fields_are_named_and_the_yaml_still_comes_out() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: w }\n\
             spec:\n  detach: false\n  netBurst: 1mb\n  netBps: 10mbit\n  containers:\n  \
             - { image: w, devices: [/dev/fuse], gpus: '2', resources: { limits: { memory: 1g }, cpuset: '0' } }\n",
        ));
        assert!(!t.refused(), "{:?}", t.notes);
        let fields: BTreeSet<&str> = t.notes.iter().map(|n| n.field.as_str()).collect();
        for f in [
            "detach",
            "netBurst",
            "containers[0].devices",
            "containers[0].resources.cpuset",
        ] {
            assert!(fields.contains(f), "{f} not named: {fields:?}");
        }
        let dep = find(&t, "Deployment", "w");
        let c = &dep["spec"]["template"]["spec"]["containers"][0];
        // `1g` is a GiB on this engine; Kubernetes reads the same only as `1Gi`.
        assert_eq!(c["resources"]["limits"]["memory"], "1Gi");
        assert_eq!(c["resources"]["limits"]["nvidia.com/gpu"], 2);
        assert!(c.get("devices").is_none());
        let ann = &dep["spec"]["template"]["metadata"]["annotations"];
        assert_eq!(ann["kubernetes.io/egress-bandwidth"], "10M");
    }

    #[test]
    fn secret_files_become_a_projected_volume_at_run_secrets() {
        let t = translate(&docs(
            "apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: w }\n\
             spec:\n  secretFiles: true\n  containers:\n  - { name: app, image: w, envFrom: [{ secretRef: { name: db } }, { configRef: { name: cfg } }] }\n",
        ));
        let spec = &find(&t, "Deployment", "w")["spec"]["template"]["spec"];
        let c = &spec["containers"][0];
        assert_eq!(c["envFrom"][1]["configMapRef"]["name"], "cfg");
        assert!(c["envFrom"][1].get("configRef").is_none());
        assert_eq!(c["volumeMounts"][0]["mountPath"], "/run/secrets");
        assert_eq!(c["volumeMounts"][0]["name"], "app-secrets");
        assert_eq!(
            spec["volumes"][0]["projected"]["sources"][0]["secret"]["name"],
            "db"
        );
        // configFiles was not asked for: no /run/config mount.
        assert_eq!(c["volumeMounts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_volume_is_a_claim_and_a_share_mounts_its_parent_with_a_sub_path() {
        let t = translate(&docs(
            "apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: data }\n\
             spec: { quota: 10G }\n---\n\
             apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: nas }\n\
             spec: { nfs: { server: 10.0.0.5, share: /exports/media } }\n---\n\
             apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: photos }\n\
             spec: { share: { from: nas } }\n---\n\
             apiVersion: compute.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: w }\n\
             spec:\n  volumes: [{ name: p, source: photos }, { name: d, source: data }]\n  \
             containers: [{ image: w, volumeMounts: [{ name: p, mountPath: /p }, { name: d, mountPath: /d }] }]\n",
        ));
        let data = find(&t, "PersistentVolumeClaim", "data");
        assert_eq!(data["spec"]["resources"]["requests"]["storage"], "10Gi");
        assert_eq!(data["spec"]["accessModes"][0], "ReadWriteOnce");
        assert!(data["spec"].get("storageClassName").is_none());
        let nas = find(&t, "PersistentVolumeClaim", "nas");
        assert_eq!(nas["spec"]["accessModes"][0], "ReadWriteMany");
        let sc = find(&t, "StorageClass", "nfs-10-0-0-5-exports-media");
        assert_eq!(sc["provisioner"], "nfs.csi.k8s.io");
        assert_eq!(sc["reclaimPolicy"], "Retain");
        assert_eq!(
            nas["spec"]["storageClassName"],
            "nfs-10-0-0-5-exports-media"
        );
        // The share has no claim of its own.
        assert!(!t.docs.iter().any(|d| d["metadata"]["name"] == "photos"));
        let spec = &find(&t, "Deployment", "w")["spec"]["template"]["spec"];
        assert_eq!(
            spec["volumes"][0]["persistentVolumeClaim"]["claimName"],
            "nas"
        );
        assert_eq!(
            spec["volumes"][1]["persistentVolumeClaim"]["claimName"],
            "data"
        );
        let mounts = &spec["containers"][0]["volumeMounts"];
        assert_eq!(mounts[0]["subPath"], "photos");
        assert!(mounts[1].get("subPath").is_none());
    }

    #[test]
    fn webdav_an_inline_password_and_a_local_volume_without_size_are_refused() {
        for (spec, field) in [
            ("{ webdav: { server: d.example, share: /dav } }", "webdav"),
            (
                "{ cifs: { server: s, share: x, username: u, password: p } }",
                "cifs.password",
            ),
            ("{ driver: local }", "quota"),
        ] {
            let t = translate(&docs(&format!(
                "apiVersion: storage.delonix.io/v1beta1\nkind: Volume\nmetadata: {{ name: v }}\nspec: {spec}\n"
            )));
            assert!(
                t.notes.iter().any(|n| n.refused && n.field == field),
                "{field}: {:?}",
                t.notes
            );
        }
    }

    #[test]
    fn a_kind_this_slice_does_not_translate_is_named() {
        let t = translate(&docs(
            "apiVersion: networking.delonix.io/v1beta1\nkind: Network\nmetadata: { name: lan }\nspec: {}\n",
        ));
        assert!(t.docs.is_empty());
        assert_eq!(t.notes.len(), 1);
        assert_eq!(t.notes[0].doc, "Network/lan");
        assert!(!t.notes[0].refused);
    }

    #[test]
    fn sizes_and_rates_convert_to_kubernetes_quantities() {
        assert_eq!(quantity("10G").as_deref(), Some("10Gi"));
        assert_eq!(quantity("512m").as_deref(), Some("512Mi"));
        assert_eq!(quantity("1536m").as_deref(), Some("1536Mi"));
        assert_eq!(quantity("nope"), None);
        assert_eq!(bandwidth("10mbit").as_deref(), Some("10M"));
        assert_eq!(bandwidth("1mbps").as_deref(), Some("8M"));
        assert_eq!(bandwidth("fast"), None);
        assert_eq!(binary_quantity(512 << 20), "512Mi");
        assert_eq!(binary_quantity(1000), "1000");
    }
}

#[cfg(test)]
mod claim_name_tests {
    use super::*;

    fn docs(yaml: &str) -> Vec<ManifestDoc> {
        super::super::manifest::raw_docs(yaml, "test", None).unwrap()
    }

    /// A compose volume lowers to `<project>_<key>` (ADR-0127) and Kubernetes
    /// refuses `_` in a name: the claim and every `claimName` that mounts it
    /// take the DNS-1123 form together, and the note says so.
    #[test]
    fn a_volume_named_with_an_underscore_becomes_a_valid_claim_and_its_mounts_follow() {
        let t = translate(&docs(
            "apiVersion: core.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: shop_data }\nspec: { quota: 1g }\n---\n\
             apiVersion: core.delonix.io/v1beta1\nkind: Pod\nmetadata: { name: web }\nspec:\n  containers: [{ name: web, image: x, volumeMounts: [{ name: a, mountPath: /a }, { name: b, mountPath: /b }] }]\n  volumes:\n    - { name: a, persistentVolumeClaim: { claimName: shop_data } }\n    - { name: b, source: shop_data }\n",
        ));
        assert!(!t.refused(), "{:?}", t.notes);
        let pvc = t
            .docs
            .iter()
            .find(|d| d["kind"] == "PersistentVolumeClaim")
            .unwrap();
        assert_eq!(pvc["metadata"]["name"], "shop-data");
        let dep = t.docs.iter().find(|d| d["kind"] == "Deployment").unwrap();
        let vols = &dep["spec"]["template"]["spec"]["volumes"];
        assert_eq!(vols[0]["persistentVolumeClaim"]["claimName"], "shop-data");
        assert_eq!(vols[1]["persistentVolumeClaim"]["claimName"], "shop-data");
        assert!(t
            .notes
            .iter()
            .any(|n| n.doc == "Volume/shop_data" && n.field == "metadata.name" && !n.refused));
        assert_eq!(claim_name("already-valid.name"), "already-valid.name");
    }

    #[test]
    fn two_volumes_that_become_one_claim_are_refused() {
        let t = translate(&docs(
            "apiVersion: core.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: a_b }\nspec: { quota: 1g }\n---\n\
             apiVersion: core.delonix.io/v1beta1\nkind: Volume\nmetadata: { name: a-b }\nspec: { quota: 1g }\n",
        ));
        assert!(t.refused(), "{:?}", t.notes);
    }
}
