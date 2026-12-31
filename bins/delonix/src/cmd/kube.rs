//! `delonix kube generate` — generates a Kubernetes manifest (`kind: Pod`) from
//! a container or pod already running in the engine. It's the "ran it locally,
//! now give me the YAML for k8s" path (equivalent to `podman generate kube`).

use std::path::PathBuf;

use clap::Subcommand;
use serde::Deserialize;

use delonix_compute::pod::PodSpec;
use delonix_compute::Container;
use delonix_model::{Error, Result};
use delonix_state::Store;

use super::util::open_stores;

#[derive(Subcommand)]
pub enum KubeCmd {
    /// Generate a `kind: Pod` from a container or pod, to stdout.
    ///
    /// Accepts a pod name (every member) or a single container. Equivalent to
    /// `podman kube generate`.
    Generate {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::containers_or_pods))]
        name: String,
    },
    /// Run workloads from a standard Kubernetes YAML manifest.
    ///
    /// Runs `apiVersion: v1, kind: Pod` (and `apps/v1, kind: Deployment` as a
    /// single pod). Equivalent to `podman kube play`. The delonix `PodSpec`
    /// already uses k8s field names, so a plain k8s Pod runs as-is. A field the
    /// engine does not do (`livenessProbe`, `lifecycle`, `hostNetwork`…) refuses
    /// the file before anything is created.
    Play {
        /// The manifest, or `-` for stdin.
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },
}

pub fn run(action: KubeCmd) -> Result<()> {
    match action {
        KubeCmd::Generate { name } => {
            let (_images, store) = open_stores()?;
            cmd_generate(&store, &name)
        }
        KubeCmd::Play { file } => cmd_play(&file),
    }
}

/// One document of a standard Kubernetes manifest — just enough to route it:
/// the api/kind, the name/namespace, and the raw `spec` we hand to the Pod
/// deserializer (the fields already match, via `serde(rename)` on `PodSpec`).
#[derive(serde::Deserialize)]
struct KubeDoc {
    #[serde(rename = "apiVersion", default)]
    api_version: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    metadata: KubeMeta,
    #[serde(default)]
    spec: serde_yaml::Value,
}

#[derive(serde::Deserialize, Default)]
struct KubeMeta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    namespace: Option<String>,
    /// The labels. Added because the struct had none: a Kubernetes Pod's
    /// `metadata.labels` were not even parsed here, so `kube play` could not
    /// have carried them even if the pod path had taken them — and in
    /// Kubernetes those labels are the whole of how a Service finds the pod.
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
}

/// `delonix kube play <k8s.yaml>` — runs every Pod/Deployment the manifest
/// describes. A Deployment is run as a SINGLE pod from its `spec.template`
/// (replicas are a scheduler concern a single node does not own); other kinds
/// are skipped with a note rather than failing the whole file.
/// `spec.template.metadata.labels` of a Kubernetes workload, as a map.
///
/// Read with `as_str` on both sides on purpose: a label whose value YAML parsed
/// as a number or a bool (`version: 2`, `canary: true` — unquoted, which is
/// invalid in Kubernetes but common in hand-written files) is skipped rather
/// than stringified, so nothing is invented for a key that would not be legal
/// there either.
fn template_labels(spec: &serde_yaml::Value) -> std::collections::BTreeMap<String, String> {
    let Some(serde_yaml::Value::Mapping(m)) = spec
        .get("template")
        .and_then(|t| t.get("metadata"))
        .and_then(|m| m.get("labels"))
    else {
        return Default::default();
    };
    m.iter()
        .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
        .collect()
}

fn cmd_play(file: &std::path::Path) -> Result<()> {
    let read = if file == std::path::Path::new("-") {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(file)
    };
    let text = read.map_err(|e| {
        Error::Invalid(super::po::tf(
            "could not read {path}: {err}",
            &[
                ("path", &file.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
    // Every document is read before any pod is created: a file whose third
    // document does not parse creates nothing, instead of two pods.
    let pods = pods_of(&text, &file.display().to_string())?;
    if pods.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "no Pod/Deployment found in {path}",
            &[("path", &file.display().to_string())],
        )));
    }
    for p in pods {
        super::pod::create_pod(&p.name, p.namespace, p.spec, false, &p.labels)?;
        println!(
            "{}",
            super::po::tf("played pod {name}", &[("name", &p.name)])
        );
    }
    Ok(())
}

/// One pod `kube play` runs: what it read of one document.
pub(crate) struct PlayedPod {
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
    pub(crate) spec: PodSpec,
    pub(crate) labels: std::collections::BTreeMap<String, String>,
}

/// The label `manifest convert --to k8s` writes a pod's `network` into: a
/// `PodSpec` with no `network` of its own reads it back from there.
const NETWORK_LABEL: &str = "delonix.io/network";

/// What `kube play` runs of a Kubernetes YAML stream, without running it.
/// Pure, so the round-trip gate of `manifest convert --to k8s` (ADR-0123 D6)
/// reads the file the way this command does and not an imitation of it.
pub(crate) fn pods_of(text: &str, path: &str) -> Result<Vec<PlayedPod>> {
    let mut out = Vec::new();
    for doc in serde_yaml::Deserializer::from_str(text) {
        let doc = KubeDoc::deserialize(doc).map_err(|e| {
            Error::Invalid(super::po::tf(
                "invalid Kubernetes YAML in {path}: {err}",
                &[("path", path), ("err", &e.to_string())],
            ))
        })?;
        // Recognised api groups (`v1` for Pod, `apps/v1` for the workload
        // kinds, the delonix envelope for a round-tripped manifest). An
        // unfamiliar one still tries — the kind drives the routing — but we say
        // so rather than failing silently on a typo'd apiVersion.
        if !doc.api_version.is_empty()
            && !matches!(doc.api_version.as_str(), "v1" | "apps/v1")
            && !doc.api_version.starts_with("compute.delonix.io/")
        {
            super::output::warn(&super::po::tf(
                "kube play: unfamiliar apiVersion '{av}' — routing by kind anyway",
                &[("av", &doc.api_version)],
            ));
        }
        // The pod spec, and where to read it from: a Pod carries it directly; a
        // Deployment wraps it under `spec.template.spec`.
        //
        // The labels travel with it, and for a Deployment they come from the
        // TEMPLATE's metadata, not the Deployment's: in Kubernetes a Service
        // selects the labels of the pods, which is what the template carries,
        // and the two sets are allowed to differ. A template without labels
        // falls back to the workload's own, which is what a hand-written
        // manifest usually sets.
        let (name, spec_value, labels) = match doc.kind.as_str() {
            "Pod" => (
                doc.metadata.name.clone(),
                doc.spec.clone(),
                doc.metadata.labels.clone(),
            ),
            "Deployment" | "ReplicaSet" | "StatefulSet" | "DaemonSet" => {
                let tmpl = doc
                    .spec
                    .get("template")
                    .and_then(|t| t.get("spec"))
                    .cloned()
                    .ok_or_else(|| {
                        Error::Invalid(super::po::tf(
                            "{kind} '{name}' has no spec.template.spec to run",
                            &[("kind", &doc.kind), ("name", &doc.metadata.name)],
                        ))
                    })?;
                let replicas = doc.spec.get("replicas").and_then(|r| r.as_u64());
                if let Some(n) = replicas.filter(|n| *n > 1) {
                    super::output::warn(&super::po::tf(
                        "kube play: {kind} '{name}' asks for {n} replicas and runs as ONE pod",
                        &[
                            ("kind", &doc.kind),
                            ("name", &doc.metadata.name),
                            ("n", &n.to_string()),
                        ],
                    ));
                }
                let mut labels = template_labels(&doc.spec);
                if labels.is_empty() {
                    labels = doc.metadata.labels.clone();
                }
                (doc.metadata.name.clone(), tmpl, labels)
            }
            "" => continue, // empty document (trailing `---`)
            kind @ ("ConfigMap" | "Secret") => {
                let ours = if kind == "Secret" { "Secret" } else { "Config" };
                super::output::warn(&super::po::tf(
                    "kube play: {kind} '{name}' was not created — declare it as this engine's \
                     `kind: {ours}` and apply it with `delonix stack apply`",
                    &[("kind", kind), ("name", &doc.metadata.name), ("ours", ours)],
                ));
                continue;
            }
            other => {
                super::output::warn(&super::po::tf(
                    "kube play: skipping unsupported kind '{kind}'",
                    &[("kind", other)],
                ));
                continue;
            }
        };
        if name.is_empty() {
            return Err(Error::Invalid(
                super::po::t("kube play: a workload has no metadata.name").into(),
            ));
        }
        let mut spec_value = spec_value;
        if let (Some(net), Some(m)) = (labels.get(NETWORK_LABEL), spec_value.as_mapping_mut()) {
            let key = serde_yaml::Value::from("network");
            if !m.contains_key(&key) {
                m.insert(key, serde_yaml::Value::from(net.as_str()));
            }
        }
        super::manifest::check_played_pod(&name, &spec_value, path)?;
        let spec: PodSpec = serde_yaml::from_value(spec_value).map_err(|e| {
            Error::Invalid(super::po::tf(
                "pod '{name}': {err} (a Kubernetes field delonix does not support yet?)",
                &[("name", &name), ("err", &e.to_string())],
            ))
        })?;
        out.push(PlayedPod {
            name,
            namespace: doc.metadata.namespace.clone(),
            spec,
            labels,
        });
    }
    Ok(out)
}

fn cmd_generate(store: &Store, name: &str) -> Result<()> {
    // A pod is DERIVED from its member containers — the member carries the pod
    // name in the `delonix.io/pod` LABEL (its `.pod` field holds the netns name,
    // `pod-<name>`, not the pod name, which is why the old guards never matched a
    // real pod). Detect by that label: any member → generate the whole pod; else
    // a lone container.
    let members: Vec<Container> = store
        .list()?
        .into_iter()
        .filter(|c| c.labels.get(super::pod::POD_LABEL).map(String::as_str) == Some(name))
        .collect();
    let members = if members.is_empty() {
        vec![store.load(name).map_err(|_| {
            Error::NotFound(super::po::tf(
                "pod or container '{name}' — nothing to generate",
                &[("name", name)],
            ))
        })?]
    } else {
        members
    };
    print!("{}", pod_manifest(name, &members));
    Ok(())
}

/// Pure function: builds the `kind: Pod` YAML (testable without a Store).
fn pod_manifest(name: &str, members: &[Container]) -> String {
    let mut y = String::new();
    y.push_str("apiVersion: v1\n");
    y.push_str("kind: Pod\n");
    y.push_str("metadata:\n");
    y.push_str(&format!("  name: {name}\n"));
    y.push_str("  labels:\n");
    y.push_str(&format!("    app: {name}\n"));
    y.push_str("spec:\n");
    y.push_str("  containers:\n");
    for c in members {
        y.push_str(&format!("    - name: {}\n", c.name));
        y.push_str(&format!("      image: {}\n", c.image));
        if !c.command.is_empty() {
            y.push_str(&format!("      command: [{}]\n", quote(&c.command[0])));
            if c.command.len() > 1 {
                let args: Vec<String> = c.command[1..].iter().map(|a| quote(a)).collect();
                y.push_str(&format!("      args: [{}]\n", args.join(", ")));
            }
        }
        y.push_str("      resources:\n");
        y.push_str("        limits:\n");
        // cpus (cores) → k8s millicores; memory as-is (e.g. `64M` → `64Mi`, approx).
        if let Ok(cpus) = c.cpus.parse::<f64>() {
            y.push_str(&format!("          cpu: \"{}m\"\n", (cpus * 1000.0) as i64));
        }
        if c.memory_max != "max" {
            y.push_str(&format!("          memory: \"{}i\"\n", c.memory_max));
        }
    }
    y
}

/// YAML double-quoted-scalar escaping.
///
/// BUG FOUND: this used to be a bare `format!("\"{s}\"")` with no escaping
/// at all. `command`/`args` come from the container's own record (whatever
/// the user or an image entrypoint originally set), and this manifest's
/// whole point is to be piped into `kubectl apply -f -`. A command
/// containing an embedded `"` (`sh -c 'echo "hi"'`) produced `["echo
/// "hi""]` — invalid YAML, `kubectl` rejects it outright. A command
/// containing a raw newline would be worse: it injects a literal line
/// break into the document, potentially adding sibling keys the emitter
/// never intended. Proper YAML double-quoted scalars escape `\`/`"` and
/// control characters — this covers the realistic ones without pulling in
/// a full YAML emitter for one call site.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctr(name: &str, image: &str, cmd: &[&str], cpus: &str, mem: &str) -> Container {
        let mut c = Container::new(
            "id".into(),
            name.into(),
            image.into(),
            cmd.iter().map(|s| s.to_string()).collect(),
            mem.into(),
        );
        c.cpus = cpus.into();
        c
    }

    #[test]
    fn generates_pod_with_resources_and_args() {
        let c = ctr(
            "web",
            "nginx:1.27",
            &["nginx", "-g", "daemon off;"],
            "0.5",
            "256M",
        );
        let y = pod_manifest("web", &[c]);
        assert!(y.contains("kind: Pod"));
        assert!(y.contains("name: web"));
        assert!(y.contains("image: nginx:1.27"));
        assert!(y.contains("command: [\"nginx\"]"));
        assert!(y.contains("args: [\"-g\", \"daemon off;\"]"));
        assert!(y.contains("cpu: \"500m\""));
        assert!(y.contains("memory: \"256Mi\""));
    }

    #[test]
    fn memory_max_does_not_become_a_limit() {
        // `memory_max = "max"` (no cap) must not produce an invalid `memory: "maxi"`.
        let c = ctr("x", "alpine", &["sh"], "1", "max");
        let y = pod_manifest("x", &[c]);
        assert!(
            !y.contains("memory:"),
            "there should be no memory limit: {y}"
        );
    }

    #[test]
    fn quote_escapes_quotes_and_backslash() {
        // BUG regression guard: `quote` used to be a bare `"{s}"` with no
        // escaping — `sh -c 'echo "hi"'` produced `["echo "hi""]`, invalid
        // YAML that `kubectl apply -f -` rejects outright.
        assert_eq!(quote(r#"echo "hi""#), r#""echo \"hi\"""#);
        assert_eq!(quote(r"C:\path"), r#""C:\\path""#);
    }

    #[test]
    fn quote_escapes_newlines_instead_of_injecting_them() {
        // A raw embedded newline would inject a literal line break into the
        // emitted document — potentially adding sibling keys the emitter
        // never intended. Must come out as the two-character escape `\n`,
        // not an actual newline byte.
        let q = quote("line1\nline2");
        assert_eq!(q, r#""line1\nline2""#);
        assert!(!q.contains('\n'), "must not contain a real line break");
    }

    #[test]
    fn generates_pod_with_command_containing_quotes_produces_valid_yaml() {
        let c = ctr("web", "alpine", &["sh", "-c", r#"echo "hi""#], "0.1", "64M");
        let y = pod_manifest("web", &[c]);
        assert!(y.contains(r#""echo \"hi\"""#), "{y}");
        // A quick sanity check that the offending pattern from the bug
        // report (unescaped adjacent quotes) is gone.
        assert!(!y.contains(r#""echo "hi"""#));
    }
}

#[cfg(test)]
mod template_label_tests {
    /// A Deployment's Service selects the TEMPLATE's labels, which may differ
    /// from the Deployment's own. Reading the wrong set is how a played
    /// Deployment would answer to a name nothing resolves.
    #[test]
    fn a_deployments_labels_come_from_its_template() {
        let spec: serde_yaml::Value = serde_yaml::from_str(
            "template:\n  metadata:\n    labels:\n      app: web\n      tier: front\n  spec:\n    containers: []\n",
        )
        .unwrap();
        let got = super::template_labels(&spec);
        assert_eq!(got.get("app").map(String::as_str), Some("web"));
        assert_eq!(got.get("tier").map(String::as_str), Some("front"));
    }

    /// No template labels: empty, so the caller falls back to the workload's own.
    /// `manifest convert --to k8s` writes a pod's `network` as a label of the
    /// template; reading it back is what keeps the round trip (ADR-0123 D6).
    /// A `network` the spec writes itself wins over the label.
    #[test]
    fn the_network_label_comes_back_as_the_network() {
        let y = "apiVersion: apps/v1\nkind: Deployment\nmetadata: { name: web }\n\
                 spec:\n  template:\n    metadata: { labels: { delonix.io/network: blog-net } }\n\
                 \x20   spec: { containers: [{ image: nginx }] }\n\
                 ---\napiVersion: v1\nkind: Pod\n\
                 metadata: { name: api, labels: { delonix.io/network: blog-net } }\n\
                 spec: { network: other, containers: [{ image: api }] }\n";
        let pods = super::pods_of(y, "test").unwrap();
        assert_eq!(pods[0].spec.network, "blog-net");
        assert_eq!(pods[1].spec.network, "other");
    }

    /// What the engine does not do refuses the file, at both levels of the spec,
    /// instead of running a pod without it (#1779).
    #[test]
    fn a_field_the_engine_does_not_do_refuses_the_file() {
        let play = |extra: &str| {
            let y = format!("apiVersion: v1\nkind: Pod\nmetadata: {{ name: e2 }}\nspec:\n{extra}");
            super::pods_of(&y, "test").map(|p| p.len())
        };
        let one = "  containers:\n  - image: alpine\n";
        assert_eq!(play(one).unwrap(), 1);
        for (field, spec) in [
            ("hostNetwork", format!("  hostNetwork: true\n{one}")),
            (
                "livenessProbe",
                format!("{one}    livenessProbe: {{ exec: {{ command: [\"false\"] }} }}\n"),
            ),
            ("bogus", format!("{one}    bogus: 1\n")),
        ] {
            let e = play(&spec).unwrap_err().to_string();
            assert!(e.contains(field), "{e}");
        }
    }

    #[test]
    fn a_template_without_labels_is_empty() {
        let spec: serde_yaml::Value =
            serde_yaml::from_str("template:\n  spec:\n    containers: []\n").unwrap();
        assert!(super::template_labels(&spec).is_empty());
    }

    /// An unquoted value YAML read as a number or a bool is skipped, not
    /// stringified: Kubernetes would not take it either, and inventing `"2"`
    /// for `version: 2` would make a selector match here and nowhere else.
    #[test]
    fn a_non_string_value_is_skipped() {
        let spec: serde_yaml::Value = serde_yaml::from_str(
            "template:\n  metadata:\n    labels:\n      app: web\n      version: 2\n      canary: true\n",
        )
        .unwrap();
        let got = super::template_labels(&spec);
        assert_eq!(got.len(), 1, "only the string label: {got:?}");
        assert!(got.contains_key("app"));
    }
}
