//! ADR-0127 D2's parity gate: `compose up` and the `stack apply` of a Stack
//! with `spec.compose` run the same containers.
//!
//! Over every template `init -t` ships, the run options each path produces for
//! each service are serialized and compared FIELD BY FIELD. A field is either
//! equal as it stands, or listed in [`SHAPED`] with the reason the two paths
//! write it differently and the normalization that compares what it means. A
//! field added to `RunOpts` later is compared by default: it passes only while
//! both paths leave it equal.
//!
//! What this cannot see: what each path adds at create time on the node — the
//! peers' `/etc/hosts` entries, the config-hash and image labels of `compose
//! up`, the pod's address labels. Those are runtime, and tested where they are
//! written.

use super::lower::{lower_stack_compose, LOWERED_SERVICE};
use super::*;
use serde_json::Value;

/// The fields the two paths write differently by construction, and why. Each
/// is compared through its normalization in [`normalized`]; `namespace` is
/// asserted on its own, and `quiet` (the CLI's printing) is the one set aside.
const SHAPED: &[(&str, &str)] = &[
    (
        "name",
        "a Pod's member is `<pod>-<member>`; compared as the hostname, which is the pod's name and compose's container name",
    ),
    ("hostname", "compose leaves it to the container's name, a Pod sets the pod's name"),
    (
        "net",
        "a member joins the pod's netns (`host` + `pod`); compared against the Pod's `network`",
    ),
    ("pod", "the member's netns, which only a Pod has"),
    ("env", "compared as the environment the process starts with"),
    ("env_file", "compose reads the file; a Pod reads the Secret made from it"),
    ("secret", "the Secret an `env_file` became"),
    ("ports", "the same publish in two spellings (`8080:80` and `8080:80/tcp`)"),
    ("volumes", "a bind as written (`<dir>/./tls`) and normalized (`<dir>/tls`)"),
    ("memory", "compose's `512m` and Kubernetes' `512Mi`: compared in bytes"),
    ("cpus", "`0.5` and `cpu: 500m` → `0.5`: compared as a number"),
    (
        "labels",
        "compose stamps its project/service and the config hash, a Pod its membership: compared without `delonix.io/` keys",
    ),
    (
        "namespace",
        "the Stack's, which `compose up` has none of: asserted to be exactly the Stack's on every Pod, then set aside",
    ),
    (
        "quiet",
        "how the creating CLI prints, not the container: compose prints a line per service, `create_pod` one per member",
    ),
    (
        "stop_timeout",
        "compose keeps `stop_grace_period` for `down`; a Pod carries it on each member",
    ),
];

/// One service as the process will see it, after each field's normalization.
fn normalized(mut opts: Value, env: BTreeMap<String, String>, network: &str) -> Value {
    let o = opts.as_object_mut().unwrap();
    let take = |o: &mut serde_json::Map<String, Value>, k: &str| o.remove(k).unwrap_or(Value::Null);
    let hostname = match take(o, "hostname") {
        Value::String(h) => h,
        _ => take(o, "name").as_str().unwrap_or_default().to_string(),
    };
    o.remove("name");
    o.insert("hostname".into(), Value::String(hostname));
    for k in [
        "net",
        "pod",
        "env",
        "env_file",
        "secret",
        "quiet",
        "namespace",
    ] {
        o.remove(k);
    }
    o.insert("network".into(), Value::String(network.to_string()));
    o.insert("environment".into(), serde_json::to_value(env).unwrap());
    let mut ports: Vec<String> = take(o, "ports")
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let p = p.as_str().unwrap();
            let (body, proto) = p.rsplit_once('/').unwrap_or((p, "tcp"));
            let mut parts: Vec<&str> = body.rsplitn(3, ':').collect();
            parts.reverse();
            let (ip, host, target) = match parts.as_slice() {
                [h, t] => ("", *h, *t),
                [ip, h, t] => (*ip, *h, *t),
                _ => panic!("port {p}"),
            };
            format!("{ip}|{host}|{target}|{proto}")
        })
        .collect();
    ports.sort();
    o.insert("ports".into(), serde_json::to_value(ports).unwrap());
    let mut volumes: Vec<String> = take(o, "volumes")
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            let v = v.as_str().unwrap();
            let (src, rest) = v.split_once(':').unwrap();
            let src: PathBuf = Path::new(src).components().collect();
            format!("{}:{rest}", src.display())
        })
        .collect();
    volumes.sort();
    o.insert("volumes".into(), serde_json::to_value(volumes).unwrap());
    let mut tmpfs: Vec<Value> = take(o, "tmpfs").as_array().cloned().unwrap_or_default();
    tmpfs.sort_by_key(|t| t.to_string());
    o.insert("tmpfs".into(), Value::Array(tmpfs));
    let memory = take(o, "memory")
        .as_str()
        .map(|m| delonix_linux::try_mem_bytes(m).unwrap());
    o.insert("memory".into(), serde_json::to_value(memory).unwrap());
    let cpus = take(o, "cpus").as_str().map(|c| c.parse::<f64>().unwrap());
    o.insert("cpus".into(), serde_json::to_value(cpus).unwrap());
    let labels: BTreeMap<String, String> = take(o, "labels")
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l.as_str()?.split_once('='))
        .filter(|(k, _)| !k.starts_with("delonix.io/"))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    o.insert("labels".into(), serde_json::to_value(labels).unwrap());
    opts
}

/// The environment a process starts with: each env file (or the Secret made
/// from it), then `env`, which wins — compose's `environment` over `env_file`,
/// and since #1403 the engine's explicit variable over the vault.
fn effective_env(files: &[PathBuf], env: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in files {
        let text = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        out.extend(delonix_model::secret::parse_env_file(&text));
    }
    for kv in env {
        let (k, v) = kv.split_once('=').unwrap_or((kv.as_str(), ""));
        out.insert(k.to_string(), v.to_string());
    }
    out
}

#[test]
fn compose_up_and_the_lowered_stack_run_the_same_containers() {
    let shaped: BTreeSet<&str> = SHAPED.iter().map(|(k, _)| *k).collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
    let mut compared = 0;
    let mut diffs: BTreeSet<String> = BTreeSet::new();
    for entry in std::fs::read_dir(&root).unwrap() {
        let template_dir = entry.unwrap().path();
        let Ok(text) = std::fs::read_to_string(template_dir.join("compose.yaml")) else {
            continue;
        };
        let template = template_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // laravel and odoo name their user; the lowering refuses them until F3
        // writes the uid (`the_templates_lower_through_a_stack`).
        if matches!(template.as_str(), "laravel" | "odoo") {
            continue;
        }
        let text = text
            .replace("__NAME__", "app")
            .replace("__TLS_PORT__", "8443")
            .replace("__PORT__", "8080")
            .replace("__TEMPLATE_VERSION__", "1");
        let dir = tempfile::tempdir().unwrap();
        let compose_path = dir.path().join("compose.yaml");
        std::fs::write(&compose_path, &text).unwrap();
        // A key the templates also set in `environment:`, so the precedence is
        // part of what is compared.
        std::fs::write(
            dir.path().join(".env"),
            "APP_ENV=from-the-file\nONLY_IN_FILE=1\n",
        )
        .unwrap();

        // `compose up`, as `compose config` resolves it (no host port drawn).
        let (compose, project, base_dir, _) = load_compose(vec![compose_path]).unwrap();
        let up = translate_with(&compose, &project, &base_dir, &[], HostPorts::Declared).unwrap();

        // The Stack.
        let docs = lower_stack_compose("app", "compose.yaml", dir.path(), Some("app")).unwrap();
        let secret_file = |name: &str| -> PathBuf {
            let d = docs
                .iter()
                .find(|d| d.kind == k::SECRET && d.metadata.name == name)
                .unwrap_or_else(|| panic!("{template}: no Secret '{name}'"));
            dir.path().join(d.spec["fromEnvFile"].as_str().unwrap())
        };
        for pod in docs.iter().filter(|d| d.kind == k::POD) {
            let service = &pod.metadata.annotations[LOWERED_SERVICE];
            let instances = crate::cmd::application::lower_pod(pod).unwrap();
            let theirs = &up.containers[service];
            assert_eq!(
                instances.len(),
                theirs.len(),
                "{template}/{service}: replicas"
            );
            let svc = &compose.services[service];
            for (inst, (compose_opts, compose_name)) in instances.iter().zip(theirs) {
                let spec: crate::cmd::container::PodSpec = manifest::spec_of(inst).unwrap();
                let network = spec.network.clone();
                let mut members = crate::cmd::container::pod_member_run_opts(
                    &inst.metadata.name,
                    inst.metadata.namespace.clone(),
                    spec,
                    "netns",
                )
                .unwrap();
                assert_eq!(members.len(), 1, "{template}/{service}: one member");
                let mine = members.remove(0);

                assert_eq!(
                    (compose_opts.namespace.as_deref(), mine.namespace.as_deref()),
                    (None, Some("app")),
                    "{template}/{service}: the Pod takes the Stack's namespace"
                );
                let theirs_env = effective_env(
                    &compose_opts
                        .env_file
                        .iter()
                        .map(PathBuf::from)
                        .collect::<Vec<_>>(),
                    &compose_opts.env,
                );
                let my_env = effective_env(
                    &mine
                        .secret
                        .iter()
                        .map(|s| secret_file(s))
                        .collect::<Vec<_>>(),
                    &mine.env,
                );
                let mut compose_opts = compose_opts.clone();
                compose_opts.stop_timeout = stop_grace(svc, service).unwrap();
                let a = normalized(
                    serde_json::to_value(&compose_opts).unwrap(),
                    theirs_env,
                    &compose_opts.net,
                );
                let b = normalized(serde_json::to_value(&mine).unwrap(), my_env, &network);
                let (a, b) = (a.as_object().unwrap(), b.as_object().unwrap());
                let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
                for key in keys {
                    if a.get(key) != b.get(key) {
                        diffs.insert(format!(
                            "`{key}`{}: compose {} | pod {}  ({template}/{service}, {compose_name})",
                            if shaped.contains(key.as_str()) { " (shaped)" } else { "" },
                            a.get(key).map(|v| v.to_string()).unwrap_or_default(),
                            b.get(key).map(|v| v.to_string()).unwrap_or_default(),
                        ));
                    }
                }
                compared += 1;
            }
        }
    }
    assert!(
        diffs.is_empty(),
        "`compose up` and the lowered Pod differ:\n{}",
        diffs.into_iter().collect::<Vec<_>>().join("\n")
    );
    // The default-profile services of the 11 templates that lower (django 4,
    // fastapi/go/nestjs/nextjs/node/rust 3 each, wordpress 2, haproxy/httpd/
    // nginx 1 each). A template that gains or loses a service updates this; a
    // gate that silently compared fewer would prove less than it says.
    assert_eq!(compared, 27, "services compared");
}

/// Every shaped field is a real `RunOpts` field: a rename there must not
/// leave this list exempting a field that no longer exists.
#[test]
fn every_shaped_field_exists() {
    let opts = serde_json::to_value(crate::cmd::container::RunOpts::default()).unwrap();
    for (field, _) in SHAPED {
        assert!(
            opts.get(*field).is_some(),
            "`{field}` is not a RunOpts field"
        );
    }
}
