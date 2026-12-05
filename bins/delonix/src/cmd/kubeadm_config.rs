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
    let mut out = format!("{init_yaml}---\n{cluster_yaml}");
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
        assert_eq!(yaml.split("---\n").count(), 2, "{yaml}");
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
    fn render_init_config_generates_2_documents_separated_by_dashes() {
        let etcd = [
            "https://10.0.1.1:2379".to_string(),
            "https://10.0.1.2:2379".to_string(),
        ];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let docs: Vec<&str> = yaml.split("---\n").collect();
        assert_eq!(docs.len(), 2, "{yaml}");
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
        assert_eq!(yaml.split("---\n").count(), 2, "{yaml}");
    }

    /// `ipvs` is the opposite: kube-proxy IS installed, and told its mode.
    #[test]
    fn kube_proxy_ipvs_renders_a_third_document_and_skips_nothing() {
        let yaml = render_init_config(&cfg(&[], "ipvs")).unwrap();
        let docs: Vec<&str> = yaml.split("---\n").collect();
        assert_eq!(docs.len(), 3, "{yaml}");
        // kube-proxy IS installed here, so the cluster must not say otherwise.
        assert!(!yaml.contains("disabled"), "{yaml}");
        assert!(docs[2].contains("kind: KubeProxyConfiguration"), "{yaml}");
        assert!(docs[2].contains(KUBE_PROXY_API_VERSION), "{yaml}");
        assert!(docs[2].contains("mode: ipvs"), "{yaml}");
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
        assert_eq!(yaml.split("---\n").count(), 2, "{yaml}");
    }
}
