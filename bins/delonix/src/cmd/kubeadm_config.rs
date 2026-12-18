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
/// (see [`ProxyBlock`]) and `extraArgs`, which stopped being a
/// `map[string]string` and became a LIST of `{name, value}` objects — see
/// [`ApiServerBlock`], where that change became load-bearing rather than
/// cosmetic.
const KUBEADM_API_VERSION: &str = "kubeadm.k8s.io/v1beta4";
/// The kube-proxy component config group — its own API, not kubeadm's.
const KUBE_PROXY_API_VERSION: &str = "kubeproxy.config.k8s.io/v1alpha1";

/// The kubelet component config group — also its own API, also not kubeadm's.
const KUBELET_API_VERSION: &str = "kubelet.config.k8s.io/v1beta1";

/// `apiserver.config.k8s.io/v1` — the API server's OWN config group, shared by
/// `EncryptionConfiguration` and `AdmissionConfiguration`. Not kubeadm's: both
/// documents are files the API server reads directly, named to it by a flag,
/// and neither ever appears in the `kubeadm init --config` stream.
const APISERVER_CONFIG_API_VERSION: &str = "apiserver.config.k8s.io/v1";
/// The Pod Security admission plugin's config group — nested INSIDE the
/// `AdmissionConfiguration`'s `plugins[].configuration`, which is why it
/// carries its own `apiVersion`/`kind` there.
const POD_SECURITY_API_VERSION: &str = "pod-security.admission.config.k8s.io/v1";
/// The audit policy's group.
const AUDIT_API_VERSION: &str = "audit.k8s.io/v1";

/// Where the three files this module renders live on every control-plane host.
///
/// They are NOT part of the `--config` stream: the stream only NAMES them, in
/// `apiServer.extraArgs`, and kubeadm turns those names into flags on the API
/// server's static pod. A name here that no file answers is a crash-looping
/// API server and an `init` hung at `wait-control-plane`, so the paths below
/// and `cluster::install_control_plane_security_files` are one change.
pub(crate) const ENCRYPTION_CONFIG_PATH: &str = "/etc/kubernetes/enc/encryption-config.yaml";
pub(crate) const ADMISSION_CONFIG_PATH: &str = "/etc/kubernetes/admission/admission-control.yaml";
pub(crate) const AUDIT_POLICY_PATH: &str = "/etc/kubernetes/audit/policy.yaml";
/// The DIRECTORIES the three files above live in — what gets mounted, since a
/// hostPath mount of a single file breaks when the file is replaced. Separate
/// constants and not a `parent()` call so they can be used in `const` context;
/// `every_mounted_directory_actually_contains_its_file` is what keeps the two
/// halves from drifting, which would be a flag naming a path outside every
/// mount and an API server that cannot read its own configuration.
pub(crate) const ENCRYPTION_CONFIG_DIR: &str = "/etc/kubernetes/enc";
pub(crate) const ADMISSION_CONFIG_DIR: &str = "/etc/kubernetes/admission";
pub(crate) const AUDIT_POLICY_DIR: &str = "/etc/kubernetes/audit";
/// The directory, not the file: it is the directory that gets mounted, and the
/// API server rotates the file inside it.
pub(crate) const AUDIT_LOG_DIR: &str = "/var/log/kubernetes/audit";
pub(crate) const AUDIT_LOG_PATH: &str = "/var/log/kubernetes/audit/audit.log";

/// The namespace Pod Security admission is exempted in.
///
/// MEASURED, on 2026-12-05, against the manifests this engine actually pins —
/// not assumed. `enforce: baseline` as a cluster-wide default rejects
/// privileged pods, and every CNI profile here ships a privileged DaemonSet,
/// so getting this wrong is a cluster whose own pod network cannot start:
///
/// | profile | namespace | survives `baseline` by |
/// |---|---|---|
/// | `cilium` | `kube-system` (`helm template --namespace kube-system`) | this exemption |
/// | `calico` | `kube-system` — the manifest creates NO namespace at all | this exemption |
/// | `flannel` | `kube-flannel` | ITS OWN label: the manifest's `Namespace` carries `pod-security.kubernetes.io/enforce: privileged` |
/// | `multus` | `kube-system` | this exemption |
///
/// Checked by downloading the pinned URLs in `net_profiles` and confirming
/// their SHA-256 against the pins there, so the table describes the bytes this
/// engine installs and not a different release of the same project.
const POD_SECURITY_EXEMPT_NAMESPACES: [&str; 1] = ["kube-system"];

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
    /// UNCONDITIONAL, like the kubelet document: there is no cluster this
    /// engine builds whose Secrets should sit in etcd in plaintext, whose
    /// namespaces should default to `privileged`, or that should be unable to
    /// say who did what.
    api_server: ApiServerBlock,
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
/// **Kind mode DOES set it, and that is not an inconsistency to fix.** A kind
/// node is a container whose kubelet reads the HOST's filesystem through the
/// inner runtime, so the defaults measure a disk the node has nothing to do
/// with; there the numbers are not a guess but upstream kind's, copied with its
/// reason (see `super::kindmode::kubelet_config_yaml`). A vm/ssh node sees its
/// own filesystem, which is why the defaults are right HERE. The two paths
/// differ because the disk underneath them differs — not because one of them
/// has been forgotten.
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

/// `ClusterConfiguration.apiServer` — the flags and mounts that make the three
/// security files above reach the API server.
///
/// This is where v1beta4's shape change stops being a detail. In v1beta3
/// `extraArgs` was a `map[string]string`; in v1beta4 it is a LIST of
/// `{name, value}` objects. A map rendered against a v1beta4 parser is not a
/// quietly-ignored field — it is a type error, so this had to arrive after P1
/// and not before it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiServerBlock {
    extra_args: Vec<ExtraArg>,
    extra_volumes: Vec<ExtraVolume>,
}

/// One `--flag=value` on the API server's command line. `value` is a `String`
/// even for the numbers and the booleans, because that is what the field is:
/// kubeadm writes it into an `args:` list verbatim. `serde_yaml` quotes
/// `"true"` and `"30"` for exactly that reason, so neither comes back as a
/// YAML bool or int.
#[derive(Serialize)]
struct ExtraArg {
    name: &'static str,
    value: String,
}

/// One hostPath mount into the API server's static pod.
///
/// Needed for every one of these files, because kubeadm's generated pod mounts
/// `/etc/kubernetes/pki` and the individual kubeconfigs — NOT `/etc/kubernetes`
/// itself. A flag naming a path the pod cannot see fails identically to a
/// missing file.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtraVolume {
    name: &'static str,
    host_path: &'static str,
    mount_path: &'static str,
    read_only: bool,
    /// `DirectoryOrCreate` throughout: the directory is what is mounted, and
    /// for the audit log the API server needs it to EXIST before it opens the
    /// file — letting the kubelet create it removes an ordering dependency on
    /// the install script having run first.
    path_type: &'static str,
}

/// `EncryptionConfiguration` — at-rest encryption for Secrets.
///
/// Why `secretbox` and not one of the others: the documentation disqualifies
/// each of the alternatives for this exact case. `aescbc` is «not recommended
/// due to CBC's vulnerability to padding oracle attacks». `aesgcm` is «not
/// recommended for use except when an automated key rotation scheme is
/// implemented», and this engine has no key rotation yet. `kms` v1 is
/// deprecated since 1.28 and v2 needs a KMS plugin, which a self-managed
/// cluster on bare hosts does not have. That leaves `secretbox`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EncryptionConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    resources: Vec<EncryptedResources>,
}

#[derive(Serialize)]
struct EncryptedResources {
    resources: Vec<&'static str>,
    /// ORDER IS THE SEMANTICS, and getting it backwards is unrecoverable data
    /// loss in one direction and a silent no-op in the other.
    ///
    /// The FIRST provider is the one used to WRITE; all of them are tried, in
    /// order, to READ. So `[secretbox, identity]` means: encrypt everything
    /// written from now on, and still read the plaintext Secrets that are
    /// already in etcd. `[identity, secretbox]` would mean: write plaintext
    /// forever, and the apply would report an encryption that never happened.
    /// Dropping `identity` entirely would mean every Secret written before
    /// this feature existed becomes undecipherable.
    providers: Vec<Provider>,
}

/// One provider: a mapping with exactly ONE key, `secretbox:` or `identity:`.
///
/// **A struct with optional fields, NOT a Rust enum**, and the reason is a
/// defect this was written as an enum first and caught by printing the
/// document. An externally-tagged `enum Provider { Secretbox(..) }` is what
/// the shape calls for in Rust, but `serde_yaml` renders an externally-tagged
/// variant as a YAML **TAG** — `- !secretbox` followed by the fields, and
/// `- !identity {}` — not as a nested mapping. That is not the API's document
/// at all: the API server, reading `providers` as a list of objects, finds no
/// `secretbox` key, and a configuration with no usable provider is a control
/// plane that does not start. `serde_yaml::to_string` reported success in both
/// cases; only reading the output showed the difference.
#[derive(Serialize, Default)]
struct Provider {
    #[serde(skip_serializing_if = "Option::is_none")]
    secretbox: Option<SecretboxProvider>,
    /// `identity: {}`, from an EMPTY STRUCT. `Option<()>` would render
    /// `identity: null`, which is a different document again.
    #[serde(skip_serializing_if = "Option::is_none")]
    identity: Option<IdentityProvider>,
}

#[derive(Serialize)]
struct SecretboxProvider {
    keys: Vec<EncryptionKey>,
}

#[derive(Serialize)]
struct EncryptionKey {
    name: String,
    /// Base64 of 32 raw bytes. Never logged, never echoed, and the file that
    /// carries it is installed 0600 — see
    /// `cluster::control_plane_security_files`.
    secret: String,
}

#[derive(Serialize)]
struct IdentityProvider {}

/// `AdmissionConfiguration` carrying the `PodSecurity` plugin's configuration.
///
/// Without this file the plugin's own defaults apply, and they are
/// `enforce: privileged` / `audit: privileged` / `warn: privileged` — which is
/// to say every namespace of every cluster this engine delivered accepted
/// privileged pods, host namespaces and hostPath mounts without so much as a
/// warning. The upstream security checklist asks for the opposite
/// («Appropriate Pod Security Standards policy is applied for all
/// namespaces»).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdmissionConfigurationYaml {
    api_version: &'static str,
    kind: &'static str,
    plugins: Vec<AdmissionPlugin>,
}

#[derive(Serialize)]
struct AdmissionPlugin {
    name: &'static str,
    configuration: PodSecurityConfiguration,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PodSecurityConfiguration {
    api_version: &'static str,
    kind: &'static str,
    /// `enforce`, `enforce-version`, ... — kebab-case keys of a map, not field
    /// names, so a `BTreeMap` keeps them verbatim and renders deterministically
    /// (same reason as `KubeletConfiguration`'s resource lists).
    defaults: BTreeMap<&'static str, &'static str>,
    exemptions: PodSecurityExemptions,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PodSecurityExemptions {
    usernames: Vec<&'static str>,
    runtime_classes: Vec<&'static str>,
    namespaces: Vec<&'static str>,
}

/// `audit.k8s.io/v1` Policy — what the API server writes a record for.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditPolicyYaml {
    api_version: &'static str,
    kind: &'static str,
    omit_stages: Vec<&'static str>,
    rules: Vec<AuditRule>,
}

/// One rule. FIRST MATCH WINS, so the order of [`audit_rules`] is the policy.
/// Every selector is optional and an omitted one matches everything, which is
/// why they are `Option` and skipped rather than rendered empty — an empty
/// `verbs: []` would read as «no verb matches».
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditRule {
    level: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    verbs: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<Vec<AuditResource>>,
    /// `rename`, NOT the struct's `rename_all = "camelCase"` — the SECOND
    /// acronym this module has had to spell by hand, after
    /// `serverTLSBootstrap`, and the one with the worse failure.
    ///
    /// camelCase of `non_resource_urls` is `nonResourceUrls`; the Kubernetes
    /// field is `nonResourceURLs`. The misspelled key would have been ignored,
    /// which leaves the first rule as a bare `level: None` with NO selector —
    /// and a rule with no selector matches EVERY request. The cluster would
    /// have had an audit policy, an audit log file, four configured retention
    /// flags, and not one record in it, forever. Found by printing the
    /// document; guarded now by
    /// `the_audit_policy_spells_every_field_as_kubernetes_does`.
    #[serde(rename = "nonResourceURLs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    non_resource_urls: Option<Vec<&'static str>>,
}

#[derive(Serialize)]
struct AuditResource {
    /// The core group is the EMPTY string, and it must be written: omitting
    /// `group` does not mean «core», it means «any group».
    group: &'static str,
    resources: Vec<&'static str>,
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

/// The API server flags that name the three files, plus the two admission
/// plugins that are recommended and not default.
///
/// **`enable-admission-plugins` carries `NodeRestriction` even though kubeadm
/// already enables it**, and that is the whole point of writing it that way.
/// kubeadm generates `--enable-admission-plugins=NodeRestriction` itself; the
/// flag is not a list that merges, it is a single string that one side wins.
/// Writing only `DenyServiceExternalIPs` here would therefore have had one of
/// two outcomes, and the bad one is silent: if this value wins, the cluster
/// LOSES `NodeRestriction` — the plugin that stops a compromised kubelet from
/// editing other nodes' objects — in exchange for gaining a lesser one. Naming
/// both makes the outcome safe whichever side wins: this value winning gives
/// both plugins, kubeadm's winning gives `NodeRestriction` alone, which is
/// today's behaviour. There is no ordering in which something is lost.
///
/// Whether kubeadm appends `extraArgs` after its own flags is NOT verified
/// here — it could not be, with no kubeadm binary available to this phase —
/// which is precisely why the value had to be written to be correct under
/// either answer rather than under the likely one.
fn apiserver_extra_args() -> Vec<ExtraArg> {
    let arg = |name: &'static str, value: &str| ExtraArg {
        name,
        value: value.to_string(),
    };
    vec![
        arg("encryption-provider-config", ENCRYPTION_CONFIG_PATH),
        // Without this, a key change needs an API server restart on every
        // control plane; with it the file is watched. It is also what makes
        // the documented 7-step key rotation possible at all without a
        // rolling restart of the control plane.
        arg("encryption-provider-config-automatic-reload", "true"),
        arg("admission-control-config-file", ADMISSION_CONFIG_PATH),
        // `DenyServiceExternalIPs`: «Use of LoadBalancer and ExternalIPs is
        // restricted» in the security checklist. See the note above on why
        // `NodeRestriction` is repeated here.
        arg(
            "enable-admission-plugins",
            "NodeRestriction,DenyServiceExternalIPs",
        ),
        arg("audit-policy-file", AUDIT_POLICY_PATH),
        arg("audit-log-path", AUDIT_LOG_PATH),
        // Retention is bounded on purpose: 10 backups of 100 MiB is at most
        // ~1 GiB of audit log per control plane, on a node whose default disk
        // this engine sizes itself. An unbounded audit log fills the root
        // filesystem of the control plane, which is a self-inflicted outage
        // with the kubelet's own disk-pressure eviction as the first symptom.
        // `audit-log-mode` is deliberately NOT set: the default is `blocking`,
        // which is the one that cannot silently drop records.
        arg("audit-log-maxage", "30"),
        arg("audit-log-maxbackup", "10"),
        arg("audit-log-maxsize", "100"),
    ]
}

/// The mounts without which every flag above names a path the static pod
/// cannot see.
fn apiserver_extra_volumes() -> Vec<ExtraVolume> {
    let ro = |name: &'static str, path: &'static str| ExtraVolume {
        name,
        host_path: path,
        mount_path: path,
        read_only: true,
        path_type: "DirectoryOrCreate",
    };
    vec![
        ro("delonix-enc", ENCRYPTION_CONFIG_DIR),
        ro("delonix-admission", ADMISSION_CONFIG_DIR),
        ro("delonix-audit-policy", AUDIT_POLICY_DIR),
        // The ONLY writable one: this is where the API server writes.
        ExtraVolume {
            name: "delonix-audit-log",
            host_path: AUDIT_LOG_DIR,
            mount_path: AUDIT_LOG_DIR,
            read_only: false,
            path_type: "DirectoryOrCreate",
        },
    ]
}

/// The audit policy, in evaluation order — FIRST MATCH WINS, so this list is
/// the policy and reordering it changes what is recorded.
///
/// The shape of the problem: a policy that records everything at
/// `RequestResponse` writes the contents of every Secret anyone reads into a
/// plaintext file on the control plane's root filesystem, which is a worse
/// leak than the one encryption at rest just closed. A policy that records
/// nothing is what this engine shipped. So:
///
/// 1. **the liveness and metrics endpoints at `None`.** The kubelet probes
///    `/readyz` on a schedule forever; recording it is pure volume.
/// 2. **Secrets, ConfigMaps and TokenReviews at `Metadata`, BEFORE the
///    read rule below.** This is the one rule whose position is load-bearing:
///    it is above rule 3 so that READING a Secret is still recorded (who read
///    which Secret, when, is the single most useful line in the log), and it
///    pins the level at `Metadata` so that no later rule can promote these
///    resources to a level that would write the secret data itself.
/// 3. **reads at `None`.** `get`/`list`/`watch` of everything else is the
///    overwhelming majority of API traffic and the least interesting.
/// 4. **everything else at `Metadata`** — every write, by whom, to what.
fn audit_rules() -> Vec<AuditRule> {
    let rule = |level: &'static str| AuditRule {
        level,
        verbs: None,
        resources: None,
        non_resource_urls: None,
    };
    vec![
        AuditRule {
            non_resource_urls: Some(vec![
                "/healthz*",
                "/livez*",
                "/readyz*",
                "/version",
                "/metrics",
            ]),
            ..rule("None")
        },
        AuditRule {
            resources: Some(vec![
                AuditResource {
                    group: "",
                    resources: vec!["secrets", "configmaps"],
                },
                AuditResource {
                    group: "authentication.k8s.io",
                    resources: vec!["tokenreviews"],
                },
            ]),
            ..rule("Metadata")
        },
        AuditRule {
            verbs: Some(vec!["get", "list", "watch"]),
            ..rule("None")
        },
        rule("Metadata"),
    ]
}

/// The `EncryptionConfiguration` document, given an already-base64 32-byte key.
///
/// Takes the key rather than making it: the key's LIFETIME is the hard part of
/// this feature and it does not belong to a renderer. Regenerating it on a
/// re-apply would leave every Secret already in etcd undecipherable, so
/// deciding whether to make a new one is `cluster`'s job, done by looking at
/// what the host already has.
pub(crate) fn render_encryption_config(key_name: &str, key_b64: &str) -> Result<String> {
    let doc = EncryptionConfigurationYaml {
        api_version: APISERVER_CONFIG_API_VERSION,
        kind: "EncryptionConfiguration",
        resources: vec![EncryptedResources {
            // `secrets` ONLY, and no wildcard. The documentation warns that a
            // wildcard sweeps in resources that then cannot be read by
            // anything that bypasses the API server, and a cluster that cannot
            // decrypt its own `apiservices` does not start. Secrets are what
            // the finding is about and what a tenant's credentials live in.
            resources: vec!["secrets"],
            providers: vec![
                Provider {
                    secretbox: Some(SecretboxProvider {
                        keys: vec![EncryptionKey {
                            name: key_name.to_string(),
                            secret: key_b64.to_string(),
                        }],
                    }),
                    ..Provider::default()
                },
                // Last, never first. See [`EncryptedResources::providers`].
                Provider {
                    identity: Some(IdentityProvider {}),
                    ..Provider::default()
                },
            ],
        }],
    };
    serde_yaml::to_string(&doc)
        .map_err(|e| Error::Invalid(format!("a gerar EncryptionConfiguration: {e}")))
}

/// The `AdmissionConfiguration` document: Pod Security Standards, enforced.
///
/// `enforce: baseline`, `warn`/`audit: restricted` — the audit's own
/// recommendation, and the shape the upstream documentation uses for exactly
/// this case: enforce the level nothing legitimate trips over, and REPORT the
/// stricter one so an operator can see what would have to change before
/// raising it. `*-version: latest` ties each to the cluster's own version
/// rather than freezing a policy revision this engine would then have to
/// remember to bump.
pub(crate) fn render_admission_config() -> Result<String> {
    let doc = AdmissionConfigurationYaml {
        api_version: APISERVER_CONFIG_API_VERSION,
        kind: "AdmissionConfiguration",
        plugins: vec![AdmissionPlugin {
            name: "PodSecurity",
            configuration: PodSecurityConfiguration {
                api_version: POD_SECURITY_API_VERSION,
                kind: "PodSecurityConfiguration",
                defaults: [
                    ("enforce", "baseline"),
                    ("enforce-version", "latest"),
                    ("audit", "restricted"),
                    ("audit-version", "latest"),
                    ("warn", "restricted"),
                    ("warn-version", "latest"),
                ]
                .into_iter()
                .collect(),
                exemptions: PodSecurityExemptions {
                    // Nothing is exempted by identity: an exempt USERNAME is a
                    // way around the policy for anyone who can authenticate as
                    // it, and this engine has no caller that needs one.
                    usernames: vec![],
                    runtime_classes: vec![],
                    namespaces: POD_SECURITY_EXEMPT_NAMESPACES.to_vec(),
                },
            },
        }],
    };
    serde_yaml::to_string(&doc)
        .map_err(|e| Error::Invalid(format!("a gerar AdmissionConfiguration: {e}")))
}

/// The audit `Policy` document. See [`audit_rules`] for why it is ordered so.
pub(crate) fn render_audit_policy() -> Result<String> {
    let doc = AuditPolicyYaml {
        api_version: AUDIT_API_VERSION,
        kind: "Policy",
        // `RequestReceived` would double every record: one when the request
        // arrives and one when it completes, and only the second carries the
        // response code.
        omit_stages: vec!["RequestReceived"],
        rules: audit_rules(),
    };
    serde_yaml::to_string(&doc).map_err(|e| Error::Invalid(format!("a gerar audit Policy: {e}")))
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
        api_server: ApiServerBlock {
            extra_args: apiserver_extra_args(),
            extra_volumes: apiserver_extra_volumes(),
        },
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
            // A numeric segment indexes a SEQUENCE. Needed from the moment
            // these documents grew lists — `resources.0.providers.0.secretbox`
            // — and `Value::get(&str)` on a sequence is `None`, which reads in
            // a test as «the field is missing» rather than «this helper cannot
            // walk here».
            cur = match part.parse::<usize>() {
                Ok(i) => cur.as_sequence()?.get(i)?,
                Err(_) => cur.get(part)?,
            };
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

    /// The keys of a YAML mapping, as a sorted `Vec` — so a test can assert
    /// the EXACT field set in both directions and catch a misspelling that an
    /// ignored-unknown-field consumer would swallow.
    fn keys_of(v: &serde_yaml::Value) -> Vec<String> {
        let mut k: Vec<String> = v
            .as_mapping()
            .unwrap_or_else(|| panic!("not a mapping: {v:?}"))
            .keys()
            .map(|k| k.as_str().unwrap_or_default().to_string())
            .collect();
        k.sort();
        k
    }

    fn api_server(yaml: &str) -> serde_yaml::Value {
        let cluster = doc_of_kind(yaml, "ClusterConfiguration");
        at(&cluster, "apiServer")
            .unwrap_or_else(|| panic!("no apiServer in:\n{yaml}"))
            .clone()
    }

    fn extra_args(yaml: &str) -> BTreeMap<String, String> {
        api_server(yaml)["extraArgs"]
            .as_sequence()
            .expect("extraArgs is a list")
            .iter()
            .map(|e| {
                (
                    e["name"].as_str().expect("name").to_string(),
                    e["value"].as_str().expect("value").to_string(),
                )
            })
            .collect()
    }

    /// Every flag that names a file must have a mount that covers that file,
    /// and every mount must be named by a flag.
    ///
    /// This is the invariant whose violation is invisible in review and fatal
    /// in production: `kubeadm`'s generated API server pod mounts
    /// `/etc/kubernetes/pki` and the individual kubeconfigs — NOT
    /// `/etc/kubernetes` — so a flag pointing at `/etc/kubernetes/enc/...`
    /// with no `extraVolumes` entry is a path that exists on the host and does
    /// not exist inside the container. The API server exits, the static pod
    /// crash-loops, and `kubeadm init` hangs at `wait-control-plane` with
    /// nothing in its own output about a missing mount.
    #[test]
    fn every_file_a_flag_names_is_inside_a_mounted_directory() {
        let etcd: [String; 0] = [];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let mounts: Vec<String> = api_server(&yaml)["extraVolumes"]
            .as_sequence()
            .expect("extraVolumes is a list")
            .iter()
            .map(|v| v["mountPath"].as_str().expect("mountPath").to_string())
            .collect();
        let covered = |path: &str| {
            mounts
                .iter()
                .any(|m| path.starts_with(&format!("{m}/")) || path == m)
        };
        for (flag, value) in extra_args(&yaml) {
            // Only the flags that name a PATH; `audit-log-maxage` names a
            // number and `enable-admission-plugins` names plugins.
            if !value.starts_with('/') {
                continue;
            }
            assert!(
                covered(&value),
                "--{flag}={value} names a path no extraVolumes entry mounts; \
                 mounts are {mounts:?}"
            );
        }
        // ... and nothing is mounted that no flag asked for: an unused
        // hostPath mount into the API server is attack surface with no
        // purpose.
        let named: Vec<String> = extra_args(&yaml).into_values().collect();
        for m in &mounts {
            assert!(
                named.iter().any(|v| v.starts_with(&format!("{m}/"))),
                "{m} is mounted but no flag names a file in it"
            );
        }
    }

    /// The directory constants and the file constants are two halves of the
    /// same fact and are written out separately, so this is what keeps them
    /// from drifting apart.
    #[test]
    fn every_mounted_directory_actually_contains_its_file() {
        for (dir, file) in [
            (ENCRYPTION_CONFIG_DIR, ENCRYPTION_CONFIG_PATH),
            (ADMISSION_CONFIG_DIR, ADMISSION_CONFIG_PATH),
            (AUDIT_POLICY_DIR, AUDIT_POLICY_PATH),
            (AUDIT_LOG_DIR, AUDIT_LOG_PATH),
        ] {
            assert!(
                file.starts_with(&format!("{dir}/")),
                "{file} is not inside {dir}"
            );
        }
    }

    /// Only the audit log is writable. A read-write hostPath mount of
    /// `/etc/kubernetes/...` into the API server would let a compromised API
    /// server rewrite the very policy that is meant to constrain it — the
    /// encryption key included.
    #[test]
    fn the_audit_log_is_the_only_mount_the_api_server_can_write() {
        let etcd: [String; 0] = [];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let writable: Vec<String> = api_server(&yaml)["extraVolumes"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter(|v| v["readOnly"].as_bool() == Some(false))
            .map(|v| v["hostPath"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(writable, vec![AUDIT_LOG_DIR.to_string()], "{yaml}");
    }

    /// Every `extraVolumes` entry carries exactly the five fields kubeadm's
    /// `HostPathMount` has, spelled as kubeadm spells them. A sixth would be
    /// ignored and a misspelled one would silently lose its meaning — the
    /// failure mode that `serverTLSBootstrap` and `nonResourceURLs` already
    /// cost this module twice.
    #[test]
    fn every_mount_spells_its_fields_as_kubeadm_does() {
        let etcd: [String; 0] = [];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let expected = vec![
            "hostPath".to_string(),
            "mountPath".to_string(),
            "name".to_string(),
            "pathType".to_string(),
            "readOnly".to_string(),
        ];
        for v in api_server(&yaml)["extraVolumes"].as_sequence().unwrap() {
            assert_eq!(keys_of(v), expected, "{v:?}");
        }
        // And `extraArgs` is the v1beta4 LIST of {name,value}, not v1beta3's
        // map: a map here is a type error against a v1beta4 parser, not a
        // field it ignores.
        for a in api_server(&yaml)["extraArgs"].as_sequence().unwrap() {
            assert_eq!(keys_of(a), vec!["name".to_string(), "value".to_string()]);
        }
    }

    /// `NodeRestriction` must still be enabled after this module starts
    /// writing `enable-admission-plugins`.
    ///
    /// kubeadm generates `--enable-admission-plugins=NodeRestriction` itself.
    /// The flag is one string, not a merging list, so whichever side wins
    /// wins entirely — and writing only `DenyServiceExternalIPs` here would
    /// mean a cluster that LOST the plugin stopping a compromised kubelet
    /// from editing other nodes' objects, in exchange for a lesser one. This
    /// test is why the value names both.
    #[test]
    fn enabling_a_plugin_never_disables_node_restriction() {
        let etcd: [String; 0] = [];
        let yaml = render_init_config(&cfg(&etcd, "iptables")).unwrap();
        let plugins = extra_args(&yaml)
            .remove("enable-admission-plugins")
            .expect("enable-admission-plugins is set");
        let listed: Vec<&str> = plugins.split(',').collect();
        assert!(
            listed.contains(&"NodeRestriction"),
            "NodeRestriction dropped from {plugins:?}"
        );
        assert!(
            listed.contains(&"DenyServiceExternalIPs"),
            "DenyServiceExternalIPs missing from {plugins:?}"
        );
    }

    /// The provider list is the semantics of this feature, in order.
    #[test]
    fn secretbox_writes_and_identity_still_reads_the_old_plaintext() {
        let yaml = render_encryption_config("delonix-key-1", "a2V5").unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let providers = at(&doc, "resources.0.providers")
            .and_then(|p| p.as_sequence())
            .unwrap_or_else(|| panic!("no providers in:\n{yaml}"));
        // FIRST is what writes. `identity` first would mean plaintext
        // forever while the apply reported an encryption.
        assert_eq!(
            keys_of(&providers[0]),
            vec!["secretbox".to_string()],
            "{yaml}"
        );
        // LAST reads what is already there. No `identity` at all would mean
        // every Secret written before this feature became undecipherable.
        assert_eq!(
            keys_of(&providers[providers.len() - 1]),
            vec!["identity".to_string()],
            "{yaml}"
        );
        // `identity: {}` — a MAPPING. `identity: null`, which a unit struct
        // or an `Option<()>` would produce, is a different document.
        assert!(
            providers[providers.len() - 1]["identity"]
                .as_mapping()
                .is_some_and(|m| m.is_empty()),
            "identity must be an empty mapping, got {:?}\n{yaml}",
            providers[providers.len() - 1]["identity"]
        );
        // The key is where the API server looks for it, verbatim.
        assert_eq!(
            at(&doc, "resources.0.providers.0.secretbox.keys.0.secret").and_then(|v| v.as_str()),
            Some("a2V5"),
            "{yaml}"
        );
        assert_eq!(
            at(&doc, "resources.0.providers.0.secretbox.keys.0.name").and_then(|v| v.as_str()),
            Some("delonix-key-1"),
            "{yaml}"
        );
        // No YAML TAG anywhere: `!secretbox` is what an externally-tagged
        // Rust enum renders as, and it is not this API's document.
        assert!(!yaml.contains('!'), "a YAML tag leaked into:\n{yaml}");
    }

    /// Secrets, and nothing wider. A wildcard sweeps in resources the cluster
    /// must be able to read before it has a working API server.
    #[test]
    fn encryption_covers_secrets_and_nothing_wider() {
        let yaml = render_encryption_config("delonix-key-1", "a2V5").unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let resources: Vec<&str> = at(&doc, "resources.0.resources")
            .and_then(|r| r.as_sequence())
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap())
            .collect();
        assert_eq!(resources, vec!["secrets"], "{yaml}");
        assert!(!yaml.contains('*'), "a wildcard resource in:\n{yaml}");
    }

    /// `enforce: baseline`, `warn`/`audit: restricted` — and the plugin's own
    /// `privileged` default nowhere in sight.
    #[test]
    fn pod_security_enforces_baseline_and_reports_restricted() {
        let yaml = render_admission_config().unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            at(&doc, "plugins.0.name").and_then(|v| v.as_str()),
            Some("PodSecurity"),
            "{yaml}"
        );
        let defaults = at(&doc, "plugins.0.configuration.defaults").unwrap();
        for (key, want) in [
            ("enforce", "baseline"),
            ("warn", "restricted"),
            ("audit", "restricted"),
            ("enforce-version", "latest"),
            ("warn-version", "latest"),
            ("audit-version", "latest"),
        ] {
            assert_eq!(
                defaults[key].as_str(),
                Some(want),
                "{key} should be {want}\n{yaml}"
            );
        }
        // The nested document carries its OWN apiVersion/kind. Without them
        // the plugin cannot decode its configuration and falls back to its
        // defaults — which are `privileged` across the board, i.e. exactly
        // the finding this closes, restored silently.
        assert_eq!(
            at(&doc, "plugins.0.configuration.kind").and_then(|v| v.as_str()),
            Some("PodSecurityConfiguration"),
            "{yaml}"
        );
        assert_eq!(
            at(&doc, "plugins.0.configuration.apiVersion").and_then(|v| v.as_str()),
            Some(POD_SECURITY_API_VERSION),
            "{yaml}"
        );
    }

    /// The exemption list against the namespaces this engine's own pinned CNI
    /// manifests install into.
    ///
    /// `enforce: baseline` rejects privileged pods, and every CNI here ships a
    /// privileged DaemonSet, so this is the test standing between a hardening
    /// and a cluster whose pod network cannot start. The table was MEASURED on
    /// 2026-12-05 by downloading the URLs pinned in `net_profiles` and
    /// checking their SHA-256 against the pins there:
    ///
    /// * cilium — `helm template --namespace kube-system`
    /// * calico — `kube-system`; the manifest declares no Namespace at all
    /// * flannel — `kube-flannel`, whose own Namespace object carries
    ///   `pod-security.kubernetes.io/enforce: privileged`
    /// * multus — `kube-system`
    #[test]
    fn every_pinned_cni_still_starts_under_the_enforced_baseline() {
        let yaml = render_admission_config().unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let exempt: Vec<&str> = at(&doc, "plugins.0.configuration.exemptions.namespaces")
            .and_then(|n| n.as_sequence())
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        for (profile, namespace, labels_itself) in [
            ("cilium", "kube-system", false),
            ("calico", "kube-system", false),
            ("flannel", "kube-flannel", true),
            ("multus", "kube-system", false),
        ] {
            if labels_itself {
                continue;
            }
            assert!(
                exempt.contains(&namespace),
                "{profile} installs a privileged DaemonSet into {namespace}, which is \
                 neither exempt ({exempt:?}) nor labelled by its own manifest — \
                 `enforce: baseline` would stop the cluster's pod network from starting"
            );
        }
        // Nothing is exempt by identity: an exempt username is a documented
        // way around the policy for anyone who can authenticate as it.
        assert!(
            at(&doc, "plugins.0.configuration.exemptions.usernames")
                .and_then(|u| u.as_sequence())
                .is_some_and(|u| u.is_empty()),
            "{yaml}"
        );
    }

    /// Every field of every audit rule, spelled as Kubernetes spells it.
    ///
    /// This is the test that would have caught `nonResourceUrls`, and the
    /// reason it is worth its length: an audit policy whose selector key is
    /// misspelled is not a policy that logs slightly the wrong thing. The key
    /// is ignored, the rule becomes a bare `level: None` matching EVERY
    /// request, and the cluster keeps an audit log that is empty forever while
    /// every flag reports success.
    #[test]
    fn the_audit_policy_spells_every_field_as_kubernetes_does() {
        let yaml = render_audit_policy().unwrap();
        assert!(
            yaml.contains("nonResourceURLs:"),
            "the URL acronym stays upper:\n{yaml}"
        );
        assert!(
            !yaml.contains("nonResourceUrls"),
            "camelCased acronym leaked:\n{yaml}"
        );
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            doc["apiVersion"].as_str(),
            Some(AUDIT_API_VERSION),
            "{yaml}"
        );
        assert_eq!(doc["kind"].as_str(), Some("Policy"), "{yaml}");
        let allowed = ["level", "verbs", "resources", "nonResourceURLs"];
        for rule in doc["rules"].as_sequence().unwrap() {
            for key in keys_of(rule) {
                assert!(
                    allowed.contains(&key.as_str()),
                    "unknown audit rule field {key:?} — an ignored key is a rule \
                     with one fewer selector, which matches MORE than intended\n{yaml}"
                );
            }
            // A rule with no level is not a rule.
            assert!(rule["level"].as_str().is_some(), "{yaml}");
        }
    }

    /// Reading a Secret is still recorded. ORDER, asserted by index — the one
    /// property of this policy that no amount of reading the YAML proves.
    ///
    /// First match wins. The `level: None` rule for `get`/`list`/`watch` is
    /// what keeps the log a reasonable size, and it would swallow Secret reads
    /// completely if it came first: the cluster would log who WROTE a Secret
    /// and never who read one, which is the wrong half.
    #[test]
    fn reading_a_secret_is_recorded_because_its_rule_comes_first() {
        let yaml = render_audit_policy().unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let rules = doc["rules"].as_sequence().unwrap();
        let mentions_secrets = |r: &serde_yaml::Value| {
            r["resources"].as_sequence().is_some_and(|rs| {
                rs.iter().any(|entry| {
                    entry["resources"]
                        .as_sequence()
                        .is_some_and(|names| names.iter().any(|n| n.as_str() == Some("secrets")))
                })
            })
        };
        let drops_reads = |r: &serde_yaml::Value| {
            r["level"].as_str() == Some("None")
                && r["verbs"]
                    .as_sequence()
                    .is_some_and(|v| v.iter().any(|x| x.as_str() == Some("get")))
        };
        let secrets_at = rules
            .iter()
            .position(mentions_secrets)
            .unwrap_or_else(|| panic!("no rule names secrets:\n{yaml}"));
        let reads_at = rules
            .iter()
            .position(drops_reads)
            .unwrap_or_else(|| panic!("no rule drops reads:\n{yaml}"));
        assert!(
            secrets_at < reads_at,
            "the secrets rule is at {secrets_at} and the drop-reads rule at {reads_at}: \
             first match wins, so reading a Secret would go unrecorded\n{yaml}"
        );
        // And the secrets rule never records the request BODY, which is the
        // secret itself — that would move the leak from etcd to a plaintext
        // file on the control plane's root filesystem.
        assert_eq!(
            rules[secrets_at]["level"].as_str(),
            Some("Metadata"),
            "{yaml}"
        );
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
