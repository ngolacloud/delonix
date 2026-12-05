//! Renders the `kubeadm init --config=...` YAML. For EVERY cluster — there is
//! no flat-flag path any more.
//!
//! **Why it used to be conditional, and why that stopped being right.** The
//! flat CLI flags (`--pod-network-cidr`, `--service-cidr`, ...) express the
//! default cluster perfectly well, and keeping them for the default meant the
//! common path carried no regression risk from this module at all. Three
//! things could not be said with flags — `etcd.external`, a kube-proxy that is
//! not the default, and `KubeProxyConfiguration.mode: ipvs` — so a config was
//! rendered only for those.
//!
//! That split cost more than it saved the moment anything ELSE needed a
//! config document. A `KubeletConfiguration` (node reservations, eviction
//! thresholds, `seccompDefault`), an `AdmissionConfiguration` for Pod Security
//! Standards, `--encryption-provider-config`, audit policy: every one of them
//! is expressed as kubeadm configuration and NONE of them can be a flag. With
//! two init paths each would have had to be implemented twice, or — worse, and
//! this is the failure mode a split path actually produces — implemented once
//! and silently absent from whichever path the operator happened to be on.
//!
//! So the config is now unconditional, and the flags it replaced are rendered
//! as the fields they map to one-for-one:
//!
//! | flat flag | field |
//! |---|---|
//! | `--control-plane-endpoint` | `ClusterConfiguration.controlPlaneEndpoint` |
//! | `--pod-network-cidr` | `ClusterConfiguration.networking.podSubnet` |
//! | `--service-cidr` | `ClusterConfiguration.networking.serviceSubnet` |
//! | `--kubernetes-version` | `ClusterConfiguration.kubernetesVersion` |
//! | `--cri-socket` | `InitConfiguration.nodeRegistration.criSocket` |
//!
//! `--upload-certs` stays a CLI flag: it asks for an ACTION (upload the certs
//! to a Secret for the other control planes to pull), not for a property of
//! the cluster, and kubeadm has no config field for it.
//!
//! Hand-built via typed structs + `serde_yaml` (already a dependency, used
//! elsewhere for manifest round-tripping) — no `kubeadm-types` crate exists or
//! is added for this.

use delonix_model::{Error, Result};
use serde::Serialize;
use std::collections::BTreeMap;

/// `v1beta4`, introduced in Kubernetes 1.31 (the release blog is titled
/// «Kubernetes v1.31: kubeadm v1beta4»), which is where `v1beta3` was
/// deprecated in its favour.
///
/// `v1beta3` is deprecated and NOT yet removed — its reference page says it
/// «will be removed in a future release, 1.34 or later», and kubeadm 1.37
/// still accepts it. So this move buys correctness ahead of a deadline rather
/// than fixing a break, which is why the audit filed it as a pattern and not
/// as a bug. The deprecation text above came from a summary of
/// <https://kubernetes.io/docs/reference/config-api/kubeadm-config.v1beta4/>
/// and its v1beta3 sibling, not from verbatim page text; it is paraphrased
/// here for that reason.
///
/// What v1beta4 changes that this module touches: `ClusterConfiguration.proxy`
/// (see [`ProxyBlock`]). What it changes that this module does NOT touch yet,
/// and that anything adding control-plane flags later must know: `extraArgs`
/// stopped being a `map[string]string` and became a LIST of `{name, value}`
/// objects, which also means duplicate flags are now expressible.
const KUBEADM_API_VERSION: &str = "kubeadm.k8s.io/v1beta4";
/// The kube-proxy component config group — its own API, not kubeadm's.
const KUBE_PROXY_API_VERSION: &str = "kubeproxy.config.k8s.io/v1alpha1";

/// The kubelet component config group — also its own API, also not kubeadm's.
const KUBELET_API_VERSION: &str = "kubelet.config.k8s.io/v1beta1";

/// kubeadm's own conventional PKI paths for the STACKED etcd case — reused
/// deliberately for the EXTERNAL case too, so anything downstream that
/// expects kubeadm's normal layout still finds these files there.
pub(crate) const KUBEADM_ETCD_CA_PATH: &str = "/etc/kubernetes/pki/etcd/ca.crt";
pub(crate) const KUBEADM_ETCD_CLIENT_CERT_PATH: &str =
    "/etc/kubernetes/pki/apiserver-etcd-client.crt";
pub(crate) const KUBEADM_ETCD_CLIENT_KEY_PATH: &str =
    "/etc/kubernetes/pki/apiserver-etcd-client.key";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    node_registration: NodeRegistration,
}

/// `kubeproxy.config.k8s.io/v1alpha1` — only rendered for `mode: ipvs`.
/// `iptables` is kubeadm's own default and is left unsaid rather than restated,
/// so the generated document never claims to configure what it did not change.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KubeProxyConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    mode: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeRegistration {
    cri_socket: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClusterConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kubernetes_version: Option<String>,
    control_plane_endpoint: String,
    networking: Networking,
    #[serde(skip_serializing_if = "Option::is_none")]
    etcd: Option<EtcdBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy: Option<ProxyBlock>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Networking {
    pod_subnet: String,
    service_subnet: String,
}

#[derive(Serialize)]
struct EtcdBlock {
    external: ExternalEtcd,
}

/// `KubeletConfiguration` — the document the vm/ssh path never had.
///
/// Until this existed, only `kindmode` wrote a kubelet config (and for an
/// unrelated reason: rootless needs `failSwapOn: false` and
/// `KubeletInUserNamespace`). On the vm/ssh path the kubelet ran on its
/// defaults, which means:
///
/// * **nothing was reserved.** Pods «can consume all the available capacity on
///   a node by default», so the node competes with its own kubelet, its own
///   CRI, `sshd` and the kernel under memory pressure — on a control plane
///   that is the API server losing to the workloads it is meant to serve.
/// * **graceful node shutdown was OFF**, because it is off exactly when
///   `shutdownGracePeriod` is zero, which is the default. Every `delonix vm
///   stop` and every reboot killed pods instead of terminating them:
///   StatefulSet pods stuck `Terminating`, volumes not detaching, and the only
///   documented remedy a manual `node.kubernetes.io/out-of-service` taint.
///
/// It is rendered in the INIT config only, and that is deliberate rather than
/// incomplete: `kubeadm join` pulls the kubelet config from the cluster's
/// `kubelet-config` ConfigMap that `init` wrote, so every node that joins
/// later inherits this without it being repeated — the same single-source
/// discipline `kindmode`'s `join_config_yaml` doc-comment already states.
///
/// # Three things it deliberately does NOT set
///
/// **`evictionHard`.** Setting ONE threshold zeroes the others — «the values
/// of other parameters will not be inherited as the default values and will be
/// set to zero» — so a config that sets one must set all five or enable
/// `MergeDefaultEvictionSettings`. Writing all five would mean choosing
/// numbers, and the documentation itself is inconsistent about what its own
/// defaults are (the *reserve-compute-resources* page omits
/// `imagefs.inodesFree`; *node-pressure-eviction* includes it). Leaving the
/// field out keeps the kubelet's own defaults, whatever they are, which is
/// strictly better than baking in a guess.
///
/// **`enforceNodeAllocatable` beyond its default `[pods]`.** Enforcing
/// `kube-reserved` or `system-reserved` requires `kubeReservedCgroup` /
/// `systemReservedCgroup` to name cgroups that must already EXIST, and the
/// kubelet refuses to start when they do not. Reserving (below) is what makes
/// the scheduler stop filling the node; enforcing additionally caps the
/// kubelet's own cgroup and is a separate change with a node-provisioning
/// half.
///
/// **`cgroupDriver`.** The vm/ssh kubelet gets its cgroup driver from
/// kubeadm's defaulting today, and that stays exactly so. The mismatch with
/// `delonix-cri`'s reported `cgroupfs` is P2 of the audit, a measured
/// conscious deviation with ADR 0038 as its exit — and the arrival of a
/// kubelet config is precisely the moment someone would be tempted to settle
/// it here, in passing, with no measurement.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KubeletConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    /// Resource names like `ephemeral-storage` are not camelCase and are not
    /// field names — they are keys of a resource-list map. A `BTreeMap` both
    /// keeps them verbatim and makes the rendering deterministic.
    kube_reserved: BTreeMap<&'static str, &'static str>,
    system_reserved: BTreeMap<&'static str, &'static str>,
    shutdown_grace_period: &'static str,
    shutdown_grace_period_critical_pods: &'static str,
    seccomp_default: bool,
    /// `rename`, NOT the struct's `rename_all = "camelCase"`.
    ///
    /// camelCase of `server_tls_bootstrap` is `serverTlsBootstrap`, and the
    /// Kubernetes field is `serverTLSBootstrap` — the acronym stays upper.
    /// The kubelet would have ignored the misspelled key, leaving the feature
    /// silently OFF while `approve_kubelet_serving_csrs` found nothing to
    /// approve and the apply reported a hardening that had not happened.
    /// Caught by printing the document, not by a test; the test that now
    /// guards it is `the_kubelet_document_spells_every_field_as_kubernetes_does`.
    #[serde(rename = "serverTLSBootstrap")]
    server_tls_bootstrap: bool,
}

/// What is reserved for the node's own software, per node.
///
/// **These numbers are a choice, not a documented default** — Kubernetes
/// prescribes none. They are sized against this engine's own default node,
/// which is 2 vCPU and 2 G (`vcpus: 2`, `memory: "2G"` in `cluster.rs`), and
/// the binding constraint is that over-reserving is as real a failure as
/// under-reserving: a 2 GiB control plane already spends most of its
/// Allocatable on etcd and the API server, and a generous reservation would
/// leave a single-node cluster unable to schedule the addons kubeadm itself
/// installs.
///
/// So: 50m CPU and 128Mi each, 100m and 256Mi in total — about 5% of the CPU
/// and 12% of the memory of the default node. Enough that the kubelet and the
/// CRI are not the first things the OOM killer reaches, small enough that what
/// a default node can run barely moves.
///
/// One `KubeletConfiguration` reaches every node through the `kubelet-config`
/// ConfigMap, so these cannot be sized per node from here even in principle;
/// a node much larger than the default is under-reserved by this, and that is
/// the known cost of the ConfigMap being shared.
const KUBE_RESERVED: [(&str, &str); 3] = [
    ("cpu", "50m"),
    ("memory", "128Mi"),
    ("ephemeral-storage", "500Mi"),
];
const SYSTEM_RESERVED: [(&str, &str); 3] = [
    ("cpu", "50m"),
    ("memory", "128Mi"),
    ("ephemeral-storage", "500Mi"),
];

/// Graceful node shutdown. Both must be non-zero for the feature to be on at
/// all — «both options should be configured appropriately and set to non-zero
/// values» — and the critical-pod slice is part of the total, not added to it.
///
/// 30s total with 10s of it reserved for critical pods: the node tells its
/// pods to terminate, waits, and still has time left to stop the static
/// control-plane pods in order. The golden image's debloat already removes
/// `unattended-upgrades`, which is the documented obstacle (its logind drop-in
/// caps the inhibitor lock at 30s), so nothing on the node fights this.
const SHUTDOWN_GRACE_PERIOD: &str = "30s";
const SHUTDOWN_GRACE_PERIOD_CRITICAL_PODS: &str = "10s";

/// `ClusterConfiguration.proxy` — v1beta4's own way to say «do not install
/// kube-proxy», and the reason this module's `kubeProxy: none` handling
/// changed shape along with the API version.
///
/// It replaces `InitConfiguration.skipPhases: [addon/kube-proxy]`, and the
/// difference is not stylistic. `skipPhases` is a property of the COMMAND
/// being run: it tells this one `kubeadm init` to skip a phase, and is not
/// recorded anywhere afterwards. `proxy.disabled` is a property of the
/// CLUSTER: it goes into the `kubeadm-config` ConfigMap, where `kubeadm
/// upgrade apply` reads it.
///
/// That matters here because `delonix cluster upgrade` runs `kubeadm upgrade
/// apply` on the leader, and upgrade re-applies the addons. With `skipPhases`
/// alone, the first upgrade of a cluster whose CNI replaces kube-proxy
/// (Cilium) would have INSTALLED kube-proxy behind the operator's back —
/// putting two owners on the service dataplane, which is the exact state the
/// `kubeProxy: none` option exists to avoid. Rendered only when it is true;
/// `proxy: {disabled: false}` would be a claim about something not chosen.
#[derive(Serialize)]
struct ProxyBlock {
    disabled: bool,
}

/// Everything the generated config needs to know. A struct and not eight
/// positional arguments: the two network fields were added after the etcd
/// ones, and a call site that silently passed `service_subnet` where
/// `pod_subnet` was expected would compile.
pub(crate) struct InitConfig<'a> {
    /// ALREADY in kubeadm's own shape (`v1.34.12`), or `None` to let kubeadm
    /// use its own version — see `cluster::kubeadm_version_arg`, which is the
    /// one place that decides it. Taking the resolved value rather than
    /// `spec.k8sVersion` is deliberate: this struct used to take the raw field
    /// and prepend `v`, which is how the `--config` path carried the exact
    /// `v1.34`-is-not-semver bug the flat-flag path did.
    pub k8s_version: Option<&'a str>,
    pub control_plane_endpoint: &'a str,
    pub pod_subnet: &'a str,
    pub service_subnet: &'a str,
    pub cri_socket: &'a str,
    /// Empty = stacked etcd (no `etcd.external` block at all).
    pub etcd_endpoints: &'a [String],
    /// `iptables` (nothing rendered), `ipvs` (a `KubeProxyConfiguration`), or
    /// `none` (the `addon/kube-proxy` phase is skipped).
    pub kube_proxy: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExternalEtcd {
    endpoints: Vec<String>,
    ca_file: String,
    cert_file: String,
    key_file: String,
}

/// Renders the `kubeadm init --config=` YAML: an `InitConfiguration`, a
/// `ClusterConfiguration`, and — only for `kubeProxy: ipvs` — a
/// `KubeProxyConfiguration`.
///
/// There used to be a `needed()` beside this function, and a guard at the top
/// that REFUSED to render a config for a default cluster on the grounds that
/// «the caller should have used the flat flags». Both are gone: there is one
/// init path now, so the question «does this need a config?» has no caller and
/// no answer. See the module header for what made the split too expensive to
/// keep.
pub(crate) fn render_init_config(cfg: &InitConfig) -> Result<String> {
    let init = InitConfigurationYaml {
        api_version: KUBEADM_API_VERSION,
        kind: "InitConfiguration",
        node_registration: NodeRegistration {
            cri_socket: cfg.cri_socket.to_string(),
        },
    };
    let cluster = ClusterConfigurationYaml {
        api_version: KUBEADM_API_VERSION,
        kind: "ClusterConfiguration",
        kubernetes_version: cfg.k8s_version.map(str::to_owned),
        control_plane_endpoint: cfg.control_plane_endpoint.to_string(),
        networking: Networking {
            pod_subnet: cfg.pod_subnet.to_string(),
            service_subnet: cfg.service_subnet.to_string(),
        },
        // Omitted for stacked etcd, which is kubeadm's own default: an
        // `etcd: {}` block would be a claim about something not configured.
        etcd: (!cfg.etcd_endpoints.is_empty()).then(|| EtcdBlock {
            external: ExternalEtcd {
                endpoints: cfg.etcd_endpoints.to_vec(),
                ca_file: KUBEADM_ETCD_CA_PATH.to_string(),
                cert_file: KUBEADM_ETCD_CLIENT_CERT_PATH.to_string(),
                key_file: KUBEADM_ETCD_CLIENT_KEY_PATH.to_string(),
            },
        }),
        // The pod network replaces kube-proxy: do not install it, and record
        // that in the cluster's own configuration so an upgrade does not put
        // it back. See [`ProxyBlock`].
        proxy: (cfg.kube_proxy == "none").then_some(ProxyBlock { disabled: true }),
    };
    let init_yaml = serde_yaml::to_string(&init)
        .map_err(|e| Error::Invalid(format!("a gerar InitConfiguration: {e}")))?;
    let cluster_yaml = serde_yaml::to_string(&cluster)
        .map_err(|e| Error::Invalid(format!("a gerar ClusterConfiguration: {e}")))?;
    // The kubelet document is UNCONDITIONAL, like the two above it: there is
    // no cluster this engine builds whose node should go unreserved or die
    // ungracefully. It comes third so the reading order is
    // node -> cluster -> kubelet, each narrower than the last.
    let kubelet = KubeletConfigurationYaml {
        api_version: KUBELET_API_VERSION,
        kind: "KubeletConfiguration",
        kube_reserved: KUBE_RESERVED.into_iter().collect(),
        system_reserved: SYSTEM_RESERVED.into_iter().collect(),
        shutdown_grace_period: SHUTDOWN_GRACE_PERIOD,
        shutdown_grace_period_critical_pods: SHUTDOWN_GRACE_PERIOD_CRITICAL_PODS,
        // RuntimeDefault as the seccomp profile for every workload that does
        // not ask for one. In the security checklist as «For nodes that
        // support it, Seccomp is enabled with appropriate syscalls profile».
        seccomp_default: true,
        // Ask the cluster for a real serving certificate instead of
        // self-signing one. This is HALF a change: the CSRs it produces are
        // signed by `kubernetes.io/kubelet-serving`, which the
        // kube-controller-manager's default signer will not auto-approve, and
        // the kubelet does NOT fall back to a self-signed certificate while it
        // waits — it requests one INSTEAD of self-signing. Left unapproved,
        // the kubelet would have no serving certificate at all and `kubectl
        // logs`/`exec` would stop working, so this flag ships together with
        // `cluster::approve_kubelet_serving_csrs`, which approves exactly the
        // CSRs belonging to the nodes this apply created. Turning it on alone
        // would have been a regression dressed as a hardening.
        server_tls_bootstrap: true,
    };
    let kubelet_yaml = serde_yaml::to_string(&kubelet)
        .map_err(|e| Error::Invalid(format!("a gerar KubeletConfiguration: {e}")))?;
    let mut out = format!("{init_yaml}---\n{cluster_yaml}---\n{kubelet_yaml}");
    if cfg.kube_proxy == "ipvs" {
        let kp = KubeProxyConfigurationYaml {
            api_version: KUBE_PROXY_API_VERSION,
            kind: "KubeProxyConfiguration",
            mode: "ipvs".to_string(),
        };
        let kp_yaml = serde_yaml::to_string(&kp)
            .map_err(|e| Error::Invalid(format!("a gerar KubeProxyConfiguration: {e}")))?;
        out.push_str("---\n");
        out.push_str(&kp_yaml);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg<'a>(etcd: &'a [String], kube_proxy: &'a str) -> InitConfig<'a> {
        InitConfig {
            k8s_version: Some("v1.34.0"),
            control_plane_endpoint: "10.0.0.1:6443",
            pod_subnet: "10.244.0.0/16",
            service_subnet: "10.96.0.0/12",
            cri_socket: "unix:///run/delonix-cri.sock",
            etcd_endpoints: etcd,
            kube_proxy,
        }
    }

    /// Parses the rendered YAML and returns the document of the given `kind`,
    /// so a test can assert on FIELD PATHS instead of on substrings.
    ///
    /// `contains("podSubnet: 10.244.0.0/16")` is satisfied by that text
    /// appearing anywhere — in the wrong document, under the wrong parent, or
    /// inside a comment. For a migration between two API versions, where the
    /// question is precisely whether a value still lands in the right place,
    /// substrings are not evidence. This also makes every test below a parse
    /// test: a rendering that is not valid YAML fails here.
    fn doc_of_kind(yaml: &str, kind: &str) -> serde_yaml::Value {
        for d in yaml.split("---\n") {
            let v: serde_yaml::Value =
                serde_yaml::from_str(d).unwrap_or_else(|e| panic!("not valid YAML: {e}\n{d}"));
            if v.get("kind").and_then(|k| k.as_str()) == Some(kind) {
                return v;
            }
        }
        panic!("no document of kind {kind} in:\n{yaml}");
    }

    /// Walks a dotted path, so an assertion names the whole location.
    fn at<'v>(v: &'v serde_yaml::Value, path: &str) -> Option<&'v serde_yaml::Value> {
        let mut cur = v;
        for part in path.split('.') {
            cur = cur.get(part)?;
        }
        Some(cur)
    }

    /// Every key of the kubelet document, spelled as KUBERNETES spells it.
    ///
    /// This is the general form of a bug this change shipped and a printout
    /// caught: serde's `rename_all = "camelCase"` renders
    /// `server_tls_bootstrap` as `serverTlsBootstrap`, while the field is
    /// `serverTLSBootstrap`. An unknown key is IGNORED by the kubelet, so the
    /// feature was silently off and nothing failed — the worst possible shape
    /// for a security setting.
    ///
    /// It asserts the key set EXACTLY, in both directions. A missing key is a
    /// setting that stopped being applied; an unexpected one is either a
    /// misspelling like that one or a field added without anybody deciding it
    /// should be there. Spelling cannot be derived from the struct here —
    /// that is precisely what was wrong — so the list is written out by hand
    /// against the Kubernetes reference.
    #[test]
    fn the_kubelet_document_spells_every_field_as_kubernetes_does() {
        let yaml = render_init_config(&cfg(&[], "iptables")).unwrap();
        let kubelet = doc_of_kind(&yaml, "KubeletConfiguration");
        let mut keys: Vec<String> = kubelet
            .as_mapping()
            .expect("the kubelet document is a mapping")
            .keys()
            .map(|k| k.as_str().unwrap_or_default().to_string())
            .collect();
        keys.sort();
        let mut expected = vec![
            "apiVersion",
            "kind",
            "kubeReserved",
            "systemReserved",
            "shutdownGracePeriod",
            "shutdownGracePeriodCriticalPods",
            "seccompDefault",
            // The acronym stays upper. `serverTlsBootstrap` is the bug.
            "serverTLSBootstrap",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected, "in:\n{yaml}");
        // And the three fields this document deliberately omits, each for a
        // reason written at [`KubeletConfigurationYaml`]. Asserted so that
        // adding one is a decision somebody makes here, with the reason in
        // front of them, instead of a line that slips in.
        for absent in ["evictionHard", "enforceNodeAllocatable", "cgroupDriver"] {
            assert!(
                kubelet.get(absent).is_none(),
                "`{absent}` is deliberately absent — see KubeletConfigurationYaml's \
                 doc-comment before adding it:\n{yaml}"
            );
        }
    }

    /// The node is protected and shuts down gracefully — the two halves of R2.
    #[test]
    fn the_node_reserves_for_itself_and_shuts_down_gracefully() {
        let yaml = render_init_config(&cfg(&[], "iptables")).unwrap();
        let k = doc_of_kind(&yaml, "KubeletConfiguration");
        for path in [
            "kubeReserved.cpu",
            "kubeReserved.memory",
            "kubeReserved.ephemeral-storage",
            "systemReserved.cpu",
            "systemReserved.memory",
            "systemReserved.ephemeral-storage",
        ] {
            let v = at(&k, path).and_then(|v| v.as_str()).unwrap_or("");
            assert!(!v.is_empty(), "nothing reserved at `{path}`:\n{yaml}");
            assert_ne!(v, "0", "`{path}` reserves nothing:\n{yaml}");
        }
        // Graceful node shutdown is OFF when either is zero, which is the
        // default and the whole defect. Both must be non-zero, and the
        // critical slice is part of the total rather than added to it, so it
        // cannot exceed it.
        let total = at(&k, "shutdownGracePeriod")
            .and_then(|v| v.as_str())
            .unwrap();
        let critical = at(&k, "shutdownGracePeriodCriticalPods")
            .and_then(|v| v.as_str())
            .unwrap();
        let secs = |s: &str| -> u64 { s.trim_end_matches('s').parse().expect("plain seconds") };
        assert!(secs(total) > 0, "graceful node shutdown is off: {total}");
        assert!(
            secs(critical) > 0,
            "critical-pod period is zero: {critical}"
        );
        assert!(
            secs(critical) < secs(total),
            "the critical-pod period ({critical}) is part of the total ({total}), \
             not added to it, so it cannot be the whole of it or more"
        );
    }

    /// Reserving is capacity taken away from pods, so the amount has to stay
    /// sane for the node this engine actually creates by default: 2 vCPU and
    /// 2 G. Over-reserving is a real failure, not a safe direction — it leaves
    /// a single-node cluster unable to schedule the addons kubeadm installs.
    #[test]
    fn the_reservations_stay_small_enough_for_the_default_two_gig_node() {
        let total_cpu_millis: u64 = [KUBE_RESERVED, SYSTEM_RESERVED]
            .iter()
            .flat_map(|t| t.iter())
            .filter(|(k, _)| *k == "cpu")
            .map(|(_, v)| v.trim_end_matches('m').parse::<u64>().unwrap())
            .sum();
        let total_mib: u64 = [KUBE_RESERVED, SYSTEM_RESERVED]
            .iter()
            .flat_map(|t| t.iter())
            .filter(|(k, _)| *k == "memory")
            .map(|(_, v)| v.trim_end_matches("Mi").parse::<u64>().unwrap())
            .sum();
        // The default node: 2 vCPU = 2000m, 2 G.
        assert!(
            total_cpu_millis <= 200,
            "reserving {total_cpu_millis}m of the default node's 2000m is over 10%"
        );
        assert!(
            total_mib <= 384,
            "reserving {total_mib}Mi of the default node's ~2048Mi leaves too little \
             for etcd and the API server on a single-node cluster"
        );
        // And not zero either, which would be the defect with extra steps.
        assert!(total_cpu_millis > 0 && total_mib > 0);
    }

    /// THE regression test for this change: the DEFAULT cluster — stacked
    /// etcd, `kubeProxy: iptables` — used to be initialised by flat flags and
    /// is now initialised by this config. Everything those flags said has to
    /// still be said, in the field each one maps to.
    ///
    /// This is the test that would have caught the migration dropping a
    /// setting, which is the whole risk of removing the flag path: a cluster
    /// that comes up with kubeadm's default pod subnet instead of the
    /// manifest's would still come up, and nothing else here would notice.
    #[test]
    fn the_default_cluster_now_renders_everything_its_flat_flags_used_to_say() {
        let yaml = render_init_config(&cfg(&[], "iptables")).unwrap();
        let cluster = doc_of_kind(&yaml, "ClusterConfiguration");
        let init = doc_of_kind(&yaml, "InitConfiguration");
        // (the flag it replaces, where it has to land, the value)
        for (flag, path, value, doc) in [
            (
                "--control-plane-endpoint",
                "controlPlaneEndpoint",
                "10.0.0.1:6443",
                &cluster,
            ),
            (
                "--pod-network-cidr",
                "networking.podSubnet",
                "10.244.0.0/16",
                &cluster,
            ),
            (
                "--service-cidr",
                "networking.serviceSubnet",
                "10.96.0.0/12",
                &cluster,
            ),
            (
                "--kubernetes-version",
                "kubernetesVersion",
                "v1.34.0",
                &cluster,
            ),
            (
                "--cri-socket",
                "nodeRegistration.criSocket",
                "unix:///run/delonix-cri.sock",
                &init,
            ),
        ] {
            assert_eq!(
                at(doc, path).and_then(|v| v.as_str()),
                Some(value),
                "`{flag}` used to carry this; now nothing does. Expected \
                 `{path}: {value}` in:\n{yaml}"
            );
        }
        // A default cluster claims nothing it did not choose.
        assert!(at(&cluster, "etcd").is_none(), "{yaml}");
        assert!(at(&cluster, "proxy").is_none(), "{yaml}");
        // InitConfiguration + ClusterConfiguration + KubeletConfiguration.
        assert_eq!(yaml.split("---\n").count(), 3, "{yaml}");
    }

    /// Both documents must carry the SAME kubeadm API version, and it must be
    /// v1beta4. A half-migrated pair is accepted by nothing and is the
    /// mistake a per-struct constant invites.
    #[test]
    fn every_kubeadm_document_is_v1beta4() {
        let etcd = ["https://10.0.1.1:2379".to_string()];
        for (etcd_eps, kp) in [
            (&[][..], "iptables"),
            (&etcd[..], "iptables"),
            (&[][..], "ipvs"),
            (&[][..], "none"),
        ] {
            let yaml = render_init_config(&cfg(etcd_eps, kp)).unwrap();
            for kind in ["InitConfiguration", "ClusterConfiguration"] {
                let d = doc_of_kind(&yaml, kind);
                assert_eq!(
                    d.get("apiVersion").and_then(|v| v.as_str()),
                    Some("kubeadm.k8s.io/v1beta4"),
                    "{kind} is not v1beta4 (kubeProxy: {kp}):\n{yaml}"
                );
            }
            // kube-proxy's component config is its OWN API group and is NOT
            // versioned with kubeadm's — asserted so a future bulk rename of
            // the constant above cannot silently take it along.
            if kp == "ipvs" {
                let d = doc_of_kind(&yaml, "KubeProxyConfiguration");
                assert_eq!(
                    d.get("apiVersion").and_then(|v| v.as_str()),
                    Some("kubeproxy.config.k8s.io/v1alpha1"),
                    "{yaml}"
                );
            }
        }
    }

    #[test]
    fn render_init_config_generates_3_documents_separated_by_dashes() {
        let etcd = [
            "https://10.0.1.1:2379".to_string(),
            "https://10.0.1.2:2379".to_string(),
        ];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let docs: Vec<&str> = yaml.split("---\n").collect();
        // Three now: the kubelet's joined the node's and the cluster's.
        assert_eq!(docs.len(), 3, "{yaml}");
        assert!(docs[2].contains("kind: KubeletConfiguration"), "{yaml}");
        assert!(docs[0].contains("kind: InitConfiguration"));
        assert!(docs[0].contains("criSocket: unix:///run/delonix-cri.sock"));
        // `skipPhases` is gone from this module entirely — `proxy.disabled`
        // replaced its only use. See [`ProxyBlock`].
        assert!(!yaml.contains("skipPhases"), "{yaml}");
        assert!(docs[1].contains("kind: ClusterConfiguration"));
        assert!(docs[1].contains("kubernetesVersion: v1.34.0"));
        assert!(docs[1].contains("controlPlaneEndpoint: 10.0.0.1:6443"));
        assert!(docs[1].contains("podSubnet: 10.244.0.0/16"));
        assert!(docs[1].contains("serviceSubnet: 10.96.0.0/12"));
        assert!(docs[1].contains("https://10.0.1.1:2379"));
        assert!(docs[1].contains("https://10.0.1.2:2379"));
        assert!(docs[1].contains(&format!("caFile: {KUBEADM_ETCD_CA_PATH}")));
        assert!(docs[1].contains(&format!("certFile: {KUBEADM_ETCD_CLIENT_CERT_PATH}")));
        assert!(docs[1].contains(&format!("keyFile: {KUBEADM_ETCD_CLIENT_KEY_PATH}")));
    }

    #[test]
    fn render_init_config_without_k8s_version_omits_the_field() {
        let etcd = ["https://10.0.1.1:2379".to_string()];
        let mut c = cfg(&etcd, "iptables");
        c.k8s_version = None;
        let yaml = render_init_config(&c).unwrap();
        assert!(!yaml.contains("kubernetesVersion"), "{yaml}");
    }

    /// Stacked etcd (the default) must not grow an `etcd:` block just because
    /// a different reason brought us onto the `--config` path. A block that
    /// claims to configure etcd and configures nothing is worse than none.
    #[test]
    fn a_config_reached_for_kube_proxy_does_not_claim_to_configure_etcd() {
        let yaml = render_init_config(&cfg(&[], "ipvs")).unwrap();
        assert!(!yaml.contains("etcd"), "{yaml}");
        assert!(!yaml.contains("caFile"), "{yaml}");
    }

    /// `kubeProxy: none` means the CNI replaces it, so kubeadm must not
    /// install it at all — two owners of the service dataplane is a cluster
    /// whose behaviour depends on who wrote a rule last.
    ///
    /// It is said with `ClusterConfiguration.proxy.disabled`, NOT with
    /// `InitConfiguration.skipPhases`, and the test asserts the absence of the
    /// old spelling as hard as the presence of the new one. `skipPhases` would
    /// still skip the phase at init time and then let `kubeadm upgrade apply`
    /// install kube-proxy on the first upgrade — see [`ProxyBlock`]. A test
    /// that only checked «kube-proxy is not installed» would pass on both.
    #[test]
    fn kube_proxy_none_is_disabled_in_the_cluster_config_not_skipped_for_one_command() {
        let yaml = render_init_config(&cfg(&[], "none")).unwrap();
        let cluster = doc_of_kind(&yaml, "ClusterConfiguration");
        assert_eq!(
            at(&cluster, "proxy.disabled").and_then(|v| v.as_bool()),
            Some(true),
            "{yaml}"
        );
        assert!(
            !yaml.contains("skipPhases"),
            "`skipPhases` is per-command and does not survive an upgrade; \
             `proxy.disabled` is the cluster's own configuration:\n{yaml}"
        );
        assert!(!yaml.contains("addon/kube-proxy"), "{yaml}");
        // Nothing to configure if it is never installed.
        assert!(!yaml.contains("KubeProxyConfiguration"), "{yaml}");
        assert_eq!(yaml.split("---\n").count(), 3, "{yaml}");
    }

    /// `ipvs` is the opposite: kube-proxy IS installed, and told its mode.
    #[test]
    fn kube_proxy_ipvs_renders_a_third_document_and_skips_nothing() {
        let yaml = render_init_config(&cfg(&[], "ipvs")).unwrap();
        assert_eq!(yaml.split("---\n").count(), 4, "{yaml}");
        // kube-proxy IS installed here, so the cluster must not say otherwise.
        assert!(!yaml.contains("disabled"), "{yaml}");
        // By `kind`, not by index: the kubelet document now sits between the
        // cluster's and this one, and a positional assertion would have to be
        // edited every time the set grows — which is how a test stops
        // asserting what it was written to assert.
        let kp = doc_of_kind(&yaml, "KubeProxyConfiguration");
        assert_eq!(
            kp.get("apiVersion").and_then(|v| v.as_str()),
            Some(KUBE_PROXY_API_VERSION),
            "{yaml}"
        );
        assert_eq!(
            kp.get("mode").and_then(|v| v.as_str()),
            Some("ipvs"),
            "{yaml}"
        );
    }

    /// Both reasons at once — external etcd AND a replaced kube-proxy.
    #[test]
    fn both_reasons_at_once_render_one_coherent_document_set() {
        let etcd = ["https://10.0.1.1:2379".to_string()];
        let yaml = render_init_config(&cfg(&etcd, "none")).unwrap();
        let cluster = doc_of_kind(&yaml, "ClusterConfiguration");
        assert_eq!(
            at(&cluster, "proxy.disabled").and_then(|v| v.as_bool()),
            Some(true),
            "{yaml}"
        );
        assert_eq!(
            at(&cluster, "etcd.external.caFile").and_then(|v| v.as_str()),
            Some(KUBEADM_ETCD_CA_PATH),
            "{yaml}"
        );
        assert_eq!(yaml.split("---\n").count(), 3, "{yaml}");
    }
}
