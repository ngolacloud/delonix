//! The round-trip gate of ADR-0123 D6, over `examples/compute/` and
//! `examples/storage/`.
//!
//! Each example goes through what `delonix manifest convert --to k8s` prints
//! (`translate`, then `to_yaml`), and the YAML text is read back the way
//! `delonix kube play` reads it: one document at a time, the pod spec of a
//! workload's `spec.template.spec` deserialized as a [`PodSpec`]. The spec that
//! comes back is compared, field by field, with the spec the example wrote.
//!
//! Two lists pin what the comparison may find, and each fails when it is
//! wrong in either direction — a new entry is a regression, a missing one is
//! a fix that should shrink the list:
//!
//! - [`REFUSED`]: the fields the translator refuses (the document is not
//!   printed at all). Each is a refusal one of the ADR's tables decides.
//! - [`LOST`]: what `convert` writes into the Kubernetes YAML and `kube play`
//!   does not read back. A Kubernetes field the engine does not know is
//!   dropped by serde without a word (`PodSpec` is not `deny_unknown_fields`),
//!   so this list is the only place such a loss is seen.
//!
//! The fields the translator drops ON PURPOSE (a `Dest::Dropped` row) are not
//! compared: `convert` names each one in a warning, which is ADR-0123 D3's rule.
//!
//! A `Volume` has no way back: `kube play` plays pods, not claims. Its half of
//! the gate checks that every field with a row other than «dropped» lands in
//! the object its row names; the claim's NAME comes back through the pod's
//! `persistentVolumeClaim.claimName`, which the workload half compares.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use delonix_compute::pod::PodSpec;

use super::*;

/// The fields of the examples the translator refuses, `(file, doc, field)`.
const REFUSED: &[(&str, &str, &str)] = &[
    // `driver: nfs` with a `device`: the export is in a string the translator
    // does not read; the `nfs:` block of the same file is the form that
    // translates, and this one teaches the older spelling on purpose.
    ("storage/volume.yaml", "Volume/raw-nfs", "quota"),
    // `provision.truenas`: the export's server and path are what the NAS
    // answers at apply time, so the file holds no mount a claim could name.
    ("storage/volume.yaml", "Volume/truenas-account", "quota"),
    ("storage/volume.yaml", "Volume/truenas-dados", "quota"),
    // No maintained CSI driver mounts WebDAV (ADR-0123, open question 3).
    ("storage/volume.yaml", "Volume/webdav-cloud", "quota"),
    ("storage/volume.yaml", "Volume/webdav-cloud", "webdav"),
];

/// What `kube play` does not read back of what `convert` writes,
/// `(file, doc, field)`.
const LOST: &[(&str, &str, &str)] = &[
    // `kube play` runs Pods and Deployments; a `batch/v1` Job is skipped.
    ("compute/job.yaml", "Job/db-migrate", "kind"),
    // These four become objects or annotations beside the Deployment
    // (NetworkPolicy, pod annotations, Service, Service + Ingress), and
    // `kube play` reads only the pod.
    ("compute/pod.yaml", "Pod/full-pod", "knows"),
    ("compute/pod.yaml", "Pod/full-pod", "netBps"),
    ("compute/pod.yaml", "Pod/full-pod", "networkAlias"),
    ("compute/pod.yaml", "Pod/web", "expose"),
];

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

fn files() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for dir in ["compute", "storage"] {
        let mut names: Vec<PathBuf> = std::fs::read_dir(examples().join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
            .collect();
        names.sort();
        for p in names {
            let rel = format!("{dir}/{}", p.file_name().unwrap().to_string_lossy());
            out.push((rel, std::fs::read_to_string(&p).unwrap()));
        }
    }
    out
}

/// The engine's spellings of a restart policy, as Kubernetes writes them.
fn restart(v: &str) -> String {
    match v.to_ascii_lowercase().as_str() {
        "always" => "Always".into(),
        "on-failure" | "onfailure" => "OnFailure".into(),
        "no" | "never" => "Never".into(),
        other => other.into(),
    }
}

/// A `PodSpec` as JSON, with the spellings the engine reads as one and the
/// same thing made the same: `tcp`/`TCP`, `configRef`/`configMapRef`,
/// `512m`/`512Mi`, a volume's `source` and the claim it names.
fn normal(spec: &PodSpec, shares: &BTreeMap<String, String>) -> Value {
    let mut v = serde_json::to_value(spec).unwrap();
    if let Some(r) = v.get("restartPolicy").and_then(Value::as_str) {
        v["restartPolicy"] = json!(restart(r));
    }
    for vol in v
        .get_mut("volumes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(src) = vol
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let claim = shares.get(&src).cloned().unwrap_or(src);
            vol["source"] = Value::Null;
            vol["persistentVolumeClaim"] = json!({ "claimName": claim });
        }
    }
    for group in ["containers", "initContainers"] {
        for c in v
            .get_mut(group)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            for p in c
                .get_mut("ports")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(proto) = p.get("protocol").and_then(Value::as_str) {
                    p["protocol"] = json!(proto.to_ascii_uppercase());
                }
            }
            for e in c
                .get_mut("envFrom")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if !e["configRef"].is_null() {
                    e["configMapRef"] = e["configRef"].take();
                }
            }
            for list in ["limits", "requests"] {
                let Some(m) = c
                    .get_mut("resources")
                    .and_then(|r| r.get_mut(list))
                    .and_then(|l| l.get_mut("memory"))
                else {
                    continue;
                };
                if let Some(b) = m.as_str().and_then(delonix_linux::try_mem_bytes) {
                    *m = json!(b);
                }
            }
        }
    }
    v
}

/// The paths at which two normalised specs differ: a top-level key, or
/// `containers[i].key`. A field the translator drops on purpose is left out.
fn differences(want: &Value, got: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let keys: BTreeSet<&String> = want
        .as_object()
        .into_iter()
        .chain(got.as_object())
        .flat_map(|m| m.keys())
        .collect();
    for key in keys {
        if matches!(dest(POD_ROWS, key), Dest::Dropped(_) | Dest::Refused(_)) {
            continue;
        }
        if key == "containers" || key == "initContainers" {
            let w = want[key.as_str()].as_array().cloned().unwrap_or_default();
            let g = got[key.as_str()].as_array().cloned().unwrap_or_default();
            if w.len() != g.len() {
                out.push(key.clone());
                continue;
            }
            for (i, (w, g)) in w.iter().zip(&g).enumerate() {
                let ck: BTreeSet<&String> = w
                    .as_object()
                    .into_iter()
                    .chain(g.as_object())
                    .flat_map(|m| m.keys())
                    .collect();
                for c in ck {
                    if matches!(dest(CONTAINER_ROWS, c), Dest::Dropped(_) | Dest::Refused(_)) {
                        continue;
                    }
                    // A member the example left unnamed is named by the
                    // translator: Kubernetes requires the name.
                    if c == "name" && w[c.as_str()].is_null() {
                        continue;
                    }
                    if w[c.as_str()] != g[c.as_str()] {
                        out.push(format!("{key}[{i}].{c}"));
                    }
                }
            }
        } else if want[key.as_str()] != got[key.as_str()] {
            out.push(key.clone());
        }
    }
    out
}

/// Removes the value at `path` (`gpus`, `containers[0].resources.cpuWeight`).
fn remove(v: &mut Value, path: &str) {
    let mut cur = v;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        let (key, index) = match part.split_once('[') {
            Some((k, rest)) => (k, rest.trim_end_matches(']').parse::<usize>().ok()),
            None => (*part, None),
        };
        let last = i + 1 == parts.len();
        if last && index.is_none() {
            if let Some(m) = cur.as_object_mut() {
                m.remove(key);
            }
            return;
        }
        let Some(next) = cur.get_mut(key) else { return };
        cur = match index {
            Some(n) => match next.get_mut(n) {
                Some(x) => x,
                None => return,
            },
            None => next,
        };
    }
}

type Triple = (String, String, String);

fn triple(file: &str, doc: &str, field: &str) -> Triple {
    (file.to_string(), doc.to_string(), field.to_string())
}

fn pinned(list: &[(&str, &str, &str)]) -> BTreeSet<Triple> {
    list.iter().map(|(f, d, x)| triple(f, d, x)).collect()
}

fn literal(set: &BTreeSet<Triple>) -> String {
    set.iter()
        .map(|(f, d, x)| format!("    ({f:?}, {d:?}, {x:?}),"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_examples_survive_convert_and_kube_play() {
    let mut refused = BTreeSet::new();
    let mut lost = BTreeSet::new();
    let mut compared = 0usize;
    for (file, text) in files() {
        let docs = super::super::manifest::raw_docs(&text, &file, None).unwrap();
        let t = translate(&docs);
        for n in &t.notes {
            assert!(
                n.text != Why::NoRow.text(),
                "{file}: {} `{}` has no translation row",
                n.doc,
                n.field
            );
            if n.refused {
                refused.insert(triple(&file, &n.doc, &n.field));
            }
        }
        let shares: BTreeMap<String, String> = docs
            .iter()
            .filter(|d| d.kind == k::VOLUME)
            .filter_map(|d| {
                let s = d.spec.get("share")?;
                let p = s.get("from").or_else(|| s.get("storageRef"))?.as_str()?;
                Some((d.metadata.name.clone(), p.to_string()))
            })
            .collect();
        // The text `convert` would print, read by `kube play`'s own reader.
        let yaml = to_yaml(&t.docs).unwrap();
        let played: BTreeMap<String, PodSpec> = super::super::kube::pods_of(&yaml, &file)
            .unwrap_or_else(|e| panic!("{file}: kube play refuses what convert prints: {e}"))
            .into_iter()
            .map(|p| (p.name, p.spec))
            .collect();
        for d in &docs {
            let id = format!("{}/{}", d.kind, d.metadata.name);
            if d.kind == k::VOLUME {
                volume_lands(&file, d, &t);
                continue;
            }
            if d.kind != k::POD && d.kind != k::JOB {
                continue;
            }
            if refused.iter().any(|(f, doc, _)| *f == file && *doc == id) {
                continue;
            }
            let Some(back) = played.get(&d.metadata.name) else {
                // `kube play` runs a Deployment; it skips a Job, whole.
                assert!(
                    t.docs
                        .iter()
                        .any(|o| o["kind"] == "Job"
                            && o["metadata"]["name"] == d.metadata.name.as_str()),
                    "{file}: {id} printed no workload"
                );
                lost.insert(triple(&file, &id, "kind"));
                continue;
            };
            // The default the load gives the written Kind (ADR-0123 D2, and
            // `job::lower_job`), which `PodSpec`'s own default is not.
            let mut spec = d.spec.clone();
            if let Some(m) = spec.as_mapping_mut() {
                let key = serde_yaml::Value::from("restartPolicy");
                if !m.contains_key(&key) {
                    let default = if d.kind == k::JOB {
                        "OnFailure"
                    } else {
                        "Always"
                    };
                    m.insert(key, serde_yaml::Value::from(default));
                }
            }
            let want: PodSpec = serde_yaml::from_value(spec).unwrap();
            let (mut want, mut got) = (normal(&want, &shares), normal(back, &shares));
            // What `convert` already named in a warning as left out is not a
            // loss of the way back. The network's warning is about its
            // isolation: its name is carried, in a label.
            for n in t.notes.iter().filter(|n| n.doc == id && !n.refused) {
                if n.text != Why::NetworkIsolation.text() {
                    remove(&mut want, &n.field);
                    remove(&mut got, &n.field);
                }
            }
            for path in differences(&want, &got) {
                lost.insert(triple(&file, &id, &path));
            }
            compared += 1;
        }
    }
    assert!(
        compared >= 3,
        "only {compared} workloads compared: are the examples there?"
    );
    assert_eq!(
        refused,
        pinned(REFUSED),
        "the refusals over the examples changed; REFUSED is now:\n{}",
        literal(&refused)
    );
    assert_eq!(
        lost,
        pinned(LOST),
        "what kube play does not read back changed; LOST is now:\n{}",
        literal(&lost)
    );
}

/// A `Volume`'s fields land where their rows say.
fn volume_lands(file: &str, d: &ManifestDoc, t: &Translation) {
    let name = d.metadata.name.as_str();
    let id = format!("{}/{name}", d.kind);
    if t.notes.iter().any(|n| n.doc == id && n.refused) {
        return;
    }
    let spec = serde_json::to_value(&d.spec).unwrap();
    let find = |kind: &str, n: &str| {
        t.docs
            .iter()
            .find(|o| o["kind"] == kind && o["metadata"]["name"] == n)
    };
    if spec.get("share").is_some() {
        assert!(
            find("PersistentVolumeClaim", name).is_none(),
            "{file}: {id} is a share and has a claim of its own"
        );
        return;
    }
    let pvc = find("PersistentVolumeClaim", name)
        .unwrap_or_else(|| panic!("{file}: {id} printed no PersistentVolumeClaim"));
    let class = pvc["spec"]["storageClassName"].as_str();
    if let Some(size) = spec
        .get("quota")
        .or_else(|| spec.get("size"))
        .and_then(Value::as_str)
    {
        assert_eq!(
            pvc["spec"]["resources"]["requests"]["storage"],
            json!(quantity(size).unwrap()),
            "{file}: {id} `quota`/`size`"
        );
    }
    if let Some(pool) = spec.get("pool").and_then(Value::as_str) {
        assert_eq!(class, Some(pool), "{file}: {id} `pool`");
    }
    if let Some(modes) = spec.get("accessModes") {
        assert_eq!(
            &pvc["spec"]["accessModes"], modes,
            "{file}: {id} `accessModes`"
        );
    }
    for (block, provisioner) in [("nfs", "nfs.csi.k8s.io"), ("cifs", "smb.csi.k8s.io")] {
        if spec.get(block).is_none() {
            continue;
        }
        let sc = class
            .and_then(|c| find("StorageClass", c))
            .unwrap_or_else(|| panic!("{file}: {id} `{block}` names no StorageClass"));
        assert_eq!(sc["provisioner"], provisioner, "{file}: {id} `{block}`");
        if let Some(r) = spec.get("reclaimPolicy") {
            assert_eq!(&sc["reclaimPolicy"], r, "{file}: {id} `reclaimPolicy`");
        }
    }
}
