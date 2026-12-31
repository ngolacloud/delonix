//! The Pod-shaped `kind: Container` and `kind: Pod`: the k8s-like spec types and
//! their translation into the one run specification ([`crate::RunOpts`]).
//!
//! Pure: the translators read a spec and return a `RunOpts`, and a warning the
//! operator must see is pushed into a [`crate::Notice`] list instead of printed —
//! the interface that owns the terminal renders it in the operator's language.

use crate::{Notice, RunOpts};
use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};

/// Label that ties a container to its pod (membership, derived state).
pub const POD_LABEL: &str = "delonix.io/pod";

/// The member's position in `spec.containers`, recorded at create time on each
/// member (the history of why is in the CLI's `pod` module).
pub const POD_INDEX_LABEL: &str = "delonix.io/pod-index";

pub fn default_restart() -> String {
    "no".to_string()
}

pub fn default_true() -> bool {
    true
}

pub fn default_net() -> String {
    "host".to_string()
}

/// The declarative `Container`'s default network, which is the IMPERATIVE `run`'s
/// default and not [`default_net`]'s.
///
/// v0.2.0 made a bare `run` stop sharing the host's netns (`--net` defaults to
/// `private`) and left the declarative side on `host`, so the SAME field meant
/// opposite things depending on which door read it — the class this repo already
/// paid for with `resolve_image_ref`: a string cannot mean two things depending
/// on the entry point. Measured on 2026-11-22: a hand-made `container run -d`
/// against a manifest that declares it with no `network:` planned
/// `network: private → host`, i.e. a REPLACE — destroy and recreate a container
/// that was already running — so adoption was impossible without `--replace`.
///
/// `Pod` keeps [`default_net`]: the release note promises pods are unchanged, and
/// a pod always builds a netns of its own anyway.
pub fn default_net_private() -> String {
    "private".to_string()
}

/// Validates an `--add-host` entry, in the `name:ip` format (Docker's).
///
/// Returns the normalized `(name, ip)`, or the error to show. Validate HERE, at
/// the boundary, and not where the file is written: a bad entry must fail before
/// the container exists, never be dropped in silence on the next start (the trap
/// this repo has already turned into an error for `--security-opt seccomp=`,
/// `-v :z` and `--network-alias`).
///
/// The `\n` is the crux: without refusing it, an entry injects arbitrary lines
/// into `/etc/hosts` which — combined with a symlink planted by the image —
/// gave a write of chosen content outside the rootfs.
///
/// Only the `name:ip` form. The `name=ip` form was tried and removed: because
/// the `:` is looked for first, `db=2001:db8::1` split into `db=2001` + `db8::1`
/// and wrote a wrong entry without a word. Docker does not accept it.
pub fn parse_add_host(entry: &str) -> std::result::Result<(String, String), String> {
    // Split on the FIRST `:`, like Docker (`SplitN(..., 2)`). The name never
    // contains `:` (the LDH whitelist below guarantees it), so everything after
    // it is the address — and that is how an IPv6 (`db:2001:db8::1`) stays
    // whole. With `rsplit_once` the split happened on the last `:` and the IPv6
    // came out truncated; the test is what caught it.
    let Some((name, addr)) = entry.split_once(':') else {
        return Err(format!("invalid --add-host '{entry}': expected 'name:ip'"));
    };
    let (name, addr) = (name.trim(), addr.trim());
    if name.is_empty() {
        return Err(format!("invalid --add-host '{entry}': empty name"));
    }
    if name.len() > 253 {
        return Err(format!("invalid --add-host '{entry}': name too long"));
    }
    // LDH whitelist. The `.` IS allowed here — unlike `valid_container_name`,
    // which refuses it because a container name enters the holder's SHARED DNS
    // and could hijack a domain for the whole node. This is written only into
    // the container's own `/etc/hosts`.
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(format!(
            "invalid --add-host '{entry}': name may only contain letters, digits, '.', '-' and '_'"
        ));
    }
    // The address is PARSED, not copied. That is what makes injection
    // structurally impossible on this side — the same thing Docker does by
    // storing a `netip.Addr` rather than a string.
    let ip: std::net::IpAddr = addr
        .parse()
        .map_err(|_| format!("invalid --add-host '{entry}': '{addr}' is not an IP address"))?;
    Ok((name.to_string(), ip.to_string()))
}

// ===========================================================================
// Pod-shaped `kind: Container` (k8s-like) — opt-in when `spec.containers` is
// present. Normalizes to the SAME internal `RunOpts` as the flat spec, so the
// engine is untouched. v1: EXACTLY ONE container (a clear error on >1). The flat
// spec stays fully supported (back-compat); the two shapes never mix.
// ===========================================================================

/// k8s `hostAliases[]` entry: one IP, N hostnames.
#[derive(Debug, Deserialize, Serialize, Clone, schemars::JsonSchema)]
pub struct HostAlias {
    pub ip: String,
    #[serde(default)]
    pub hostnames: Vec<String>,
}

impl HostAlias {
    /// k8s (`{ip, hostnames[]}`) → docker (`name:ip`), validated by the same
    /// `--add-host` parser. A k8s entry with N names becomes N entries.
    pub fn to_add_host(&self) -> std::result::Result<Vec<String>, String> {
        let mut out = Vec::with_capacity(self.hostnames.len());
        for name in &self.hostnames {
            let (n, ip) = parse_add_host(&format!("{}:{}", name.trim(), self.ip.trim()))?;
            out.push(format!("{n}:{ip}"));
        }
        Ok(out)
    }
}

/// k8s-like Pod spec: `spec.containers[]`. Used by `kind: Container` (Pod shape,
/// 1 container) AND by `kind: Pod` (N containers sharing the pod's namespaces —
/// see `cmd::pod`).
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodSpec {
    pub containers: Vec<PodContainer>,
    /// k8s `initContainers`: each runs to completion, in order, in the pod's
    /// network namespace and with the pod's volumes, before any of
    /// `containers` starts (ADR-0123 D2). One that exits non-zero stops the
    /// pod there: its containers are not started, and the error names it.
    /// Not retried — there is no resident controller to back off and try
    /// again; a re-apply is the retry.
    #[serde(default, rename = "initContainers")]
    pub init_containers: Vec<PodContainer>,
    #[serde(default)]
    pub volumes: Vec<PodVolume>,
    /// delonix extension: the SDN network the POD's shared netns attaches to.
    ///
    /// A `<custom>` name selects that network's bridge. `host`/`none` (the default) mean
    /// "the pod's own netns on the default bridge" — a pod IS a shared netns, so it never
    /// gets the host's. They are kept as the default because every existing manifest relies
    /// on it; only a custom name changes anything.
    ///
    /// Was parsed and **entirely ignored** until v0.47.0: `create_pod` hardcoded `ingress`,
    /// so a pod declared on a custom network landed on the default bridge in silence.
    #[serde(default = "default_net")]
    pub network: String,
    /// k8s `restartPolicy`: `Always`|`OnFailure`|`Never` (delonix values also accepted).
    #[serde(default = "default_restart", rename = "restartPolicy")]
    pub restart_policy: String,
    #[serde(default)]
    pub hostname: Option<String>,
    /// delonix extension: auto-register an HTTP port in the L7 proxy.
    #[serde(default)]
    pub expose: Option<u16>,
    #[serde(default = "default_true")]
    pub detach: bool,
    /// delonix extension: the Secrets named in `envFrom` arrive as FILES under
    /// `/run/secrets/<name>` (tmpfs), not as environment variables.
    ///
    /// Not Kubernetes' shape, and deliberately so. There, a secret becomes a file
    /// by being a `volumes[].secret` mounted at a path the author chooses; here
    /// the path is fixed by the engine (`--secret-files`). Accepting the k8s
    /// shape would mean mounting at a path this engine cannot honour, which is
    /// how a container ends up with an empty directory where it expects its
    /// credentials — so that shape is refused by name and this flag is what
    /// replaces it.
    #[serde(default, rename = "secretFiles")]
    pub secret_files: bool,
    /// The same for the Configs named in `envFrom`: files under `/run/config/`.
    #[serde(default, rename = "configFiles")]
    pub config_files: bool,
    /// k8s `hostAliases`: extra `/etc/hosts` entries, in the k8s shape
    /// (`{ip, hostnames[]}`) rather than docker's `name:ip`. Same effect as
    /// `--add-host`; normalized below.
    ///
    /// Wired on purpose: without it, the SAME `kind: Container` gained or lost
    /// the feature depending on which shape of spec was used — flat had it,
    /// k8s silently did not.
    #[serde(default, rename = "hostAliases")]
    pub host_aliases: Vec<HostAlias>,
    /// k8s `shareProcessNamespace`: the pod's containers see each other's
    /// processes (shared PID namespace). Default `false`, like k8s. Honored by
    /// `kind: Pod` (see `cmd::pod`); ignored for a single `kind: Container`.
    #[serde(default, rename = "shareProcessNamespace")]
    pub share_process_namespace: bool,
    /// k8s `hostPID`: the pod's containers see the HOST's processes. Default
    /// `false`, like k8s and like `kind: Container`'s `hostPid`.
    #[serde(default, rename = "hostPID")]
    pub host_pid: bool,
    /// k8s `hostIPC`: the host's IPC namespace (System V IPC, POSIX shared
    /// memory) instead of a private one. Default `false`.
    #[serde(default, rename = "hostIPC")]
    pub host_ipc: bool,
    /// k8s `hostUsers`, and the ONE field here whose sense is inverted against
    /// the engine's own flag — which is exactly why it is spelled k8s' way and
    /// documented at length rather than mapped quietly.
    ///
    /// `hostUsers: true` (k8s' default) means the pod SHARES the host's user
    /// namespace: root inside is root outside. `hostUsers: false` asks for a
    /// user namespace of its own, which is what `kind: Container`'s
    /// `userns: true` asks for. Omitted means «whatever this engine does by
    /// default», which is not the same statement as `true`: a default can
    /// change with the host's capabilities, an explicit `true` cannot.
    #[serde(default, rename = "hostUsers")]
    pub host_users: Option<bool>,
    /// k8s `spec.securityContext`, the POD-level one — not to be confused with
    /// `containers[].securityContext` ([`PodSecurityContext`]), which is where
    /// `privileged`, `runAsUser` and the capabilities live here.
    ///
    /// Only `sysctls` has a destination at pod level. Every other k8s key is
    /// parsed and then REFUSED by name, because this struct is not
    /// `deny_unknown_fields` and the validator only looks at `spec` and
    /// `spec.containers[]`: a `securityContext.runAsUser` written here would be
    /// dropped by serde without a word, and a pod that asked not to be root
    /// would run as root with nothing printed. That is the same failure as the
    /// `valueFrom` one, one level deeper.
    /// The cgroup2 group every member shares, with the AGGREGATE ceilings of
    /// the pod.
    ///
    /// Pod level and not per container on purpose: a
    /// [`crate::CgroupParent`] is one directory with one `memory.max`, one cpu
    /// ceiling and one `pids.max` for everything inside it, which is what a pod
    /// is. Writing it per member would ask for N groups with N ceilings and
    /// mean something else. The grouped form of `kind: Container` names it
    /// `resources.cgroupParent`, with the same four keys.
    #[serde(default, rename = "cgroupParent")]
    pub cgroup_parent: Option<PodCgroupParent>,
    #[serde(default, rename = "securityContext")]
    pub security_context: Option<PodLevelSecurityContext>,
    /// delonix extension: extra DNS names the pod's address answers to.
    ///
    /// Pod level because a pod IS one netns with one address: an alias names
    /// the address, so it belongs to the thing that owns it. Carried onto every
    /// member, because the SDN's DNS index is built from the CONTAINER records
    /// and there is no record for the pod's netns itself; every member reports
    /// the same pod address, so whichever one the index reaches first, the alias
    /// resolves to the pod.
    ///
    /// The grouped form of `kind: Container` spells it `network.alias`, the flat
    /// one `networkAlias`; this is the flat spelling, as `kind: Pod` has no
    /// grouped form.
    #[serde(default, rename = "networkAlias")]
    pub network_alias: Vec<String>,
    /// delonix extension: the directed-DNS allowlist — the ONLY names this pod,
    /// as a CLIENT, is allowed to resolve.
    ///
    /// `Option` and not a plain `Vec` because three states differ and a `Vec`
    /// can only tell two apart: absent means no restriction, `knows: []` means
    /// «resolves nothing» (the engine's `--knows-none`), and a non-empty list is
    /// the allowlist. A bare `Vec` would make `knows: []` indistinguishable from
    /// a pod that never mentioned the field, i.e. would turn the strictest
    /// request into the loosest one.
    ///
    /// Pod level because the holder identifies the client by its SOURCE
    /// ADDRESS (`infra::knows_of_ip`) and a pod's members all share one. Asking
    /// for a different allowlist per member is not something this engine can
    /// honour, so the field has nowhere else to live.
    #[serde(default)]
    pub knows: Option<Vec<String>>,
    /// delonix extension: the pod's bandwidth cap, on the host side of its veth
    /// (`tc`), e.g. `10mbit`.
    ///
    /// Applied ONCE to the pod's own netns by `cmd::pod`, never through a
    /// member's `RunOpts`: a member's network is `host` (it joins the pod's
    /// netns), and `preflight` refuses a rate there with «shaping is on the
    /// ingress veth» — correctly, because the member has no veth of its own.
    /// The pod does: `pod_network` resolves `host`/`none` to the default bridge,
    /// so every pod is attached and shaping always has a target, which is the
    /// one way a pod differs from a bare `--net host` container here.
    #[serde(default, rename = "netBps")]
    pub net_bps: Option<String>,
    /// The burst allowance that goes with [`PodSpec::net_bps`], e.g. `1mb`.
    /// Meaningless alone, and refused alone — same rule as the engine's
    /// `--net-burst`.
    #[serde(default, rename = "netBurst")]
    pub net_burst: Option<String>,
    /// k8s `terminationGracePeriodSeconds`: how long a member has between
    /// `SIGTERM` and `SIGKILL` when the pod is stopped or removed. Carried as
    /// each member's `stop_timeout`, which is what `container stop` and the
    /// pod's removal already read (ADR-0123 D2). Absent keeps today's
    /// behaviour: `stop` waits 10 s, a forced removal does not wait.
    #[serde(default, rename = "terminationGracePeriodSeconds")]
    pub termination_grace_period_seconds: Option<u64>,
    /// k8s `nodeSelector`: labels this node must carry for the pod to be
    /// created on it (ADR-0123 D2). Matched against the node record's labels
    /// (`kind: Node`) plus the well-known `kubernetes.io/os`, `/arch` and
    /// `/hostname`, the way the kubelet's admission matches them; a pod whose
    /// selector does not match is refused before anything is created.
    #[serde(default, rename = "nodeSelector")]
    pub node_selector: std::collections::BTreeMap<String, String>,
    /// k8s `tolerations`: the node taints this pod accepts. A scheduler ABOVE
    /// the node reads them (ADR-0101 §3: the node advertises its taints and
    /// does not enforce them), so on this node they place nothing; their shape
    /// is checked, and they travel to the Kubernetes translation as written.
    #[serde(default)]
    pub tolerations: Vec<PodToleration>,
    /// The Pods this one waits for before `stack apply` creates it (ADR-0127,
    /// owner decision of 2026-12-11): what a compose `depends_on:` lowers to.
    /// An apply-time order and nothing else — no running pod is changed when it
    /// changes, and Kubernetes has no equivalent, so `manifest convert --to k8s`
    /// leaves it out with a note.
    #[serde(default, rename = "dependsOn", skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<PodDependency>,
}

/// One `dependsOn[]` entry: a Pod of the same manifest, by the name it is
/// written under (a Pod with `replicas` is waited for in every instance), and
/// the condition to wait for. The condition has no default: compose's own
/// default (`service_started`) and the one a Kubernetes reader would guess
/// (`Ready`) differ, and a guess here is an order nobody chose.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PodDependency {
    pub pod: String,
    pub condition: PodCondition,
}

/// What a `dependsOn` entry waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub enum PodCondition {
    /// Every member is running and, where it has a `readinessProbe`, healthy
    /// (compose `service_healthy`).
    Ready,
    /// Every member has started (compose `service_started`).
    Started,
    /// Every member has exited with code 0 (compose
    /// `service_completed_successfully`).
    Completed,
}

/// One k8s `tolerations[]` entry.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PodToleration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// `Equal` (the default) or `Exists`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `NoSchedule`, `PreferNoSchedule` or `NoExecute`; absent matches all three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toleration_seconds: Option<i64>,
}

/// Refuses a `tolerations[]` entry Kubernetes would refuse, so the translation
/// never carries one an API server rejects: an operator outside
/// `Equal`/`Exists`, an effect outside the three taint effects, `Exists` with a
/// value, or a key-less entry that is not `Exists`.
pub fn check_tolerations(owner: &str, tolerations: &[PodToleration]) -> Result<()> {
    for (i, t) in tolerations.iter().enumerate() {
        let op = t.operator.as_deref().unwrap_or("Equal");
        let bad = |why: String| {
            Err(Error::Invalid(format!(
                "Pod '{owner}': spec.tolerations[{i}]: {why}"
            )))
        };
        if op != "Equal" && op != "Exists" {
            return bad(format!("operator '{op}' is not `Equal` or `Exists`"));
        }
        if let Some(e) = t.effect.as_deref() {
            if !delonix_model::node_meta::TAINT_EFFECTS.contains(&e) {
                return bad(format!(
                    "effect '{e}' is not one of {}",
                    delonix_model::node_meta::TAINT_EFFECTS.join(", ")
                ));
            }
        }
        if op == "Exists" && t.value.is_some() {
            return bad("`Exists` takes no value".to_string());
        }
        if t.key.is_none() && op != "Exists" {
            return bad("an entry without `key` must use `operator: Exists`".to_string());
        }
    }
    Ok(())
}

/// The POD-level `securityContext`. One field works; the rest exist to be named
/// in a refusal rather than silently dropped.
#[derive(Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodLevelSecurityContext {
    /// Kernel parameters for the pod's namespaces, k8s' shape
    /// (`{name, value}`), reaching the engine's `--sysctl name=value`.
    #[serde(default)]
    pub sysctls: Vec<PodSysctl>,
    /// REFUSED: write it on the container's own `securityContext`, which this
    /// engine honours per container.
    #[serde(default, rename = "runAsUser")]
    pub run_as_user: Option<serde_json::Value>,
    /// REFUSED: no destination. Write `runAsUser` on the container instead.
    #[serde(default, rename = "runAsGroup")]
    pub run_as_group: Option<serde_json::Value>,
    /// REFUSED: this engine does not check it, and accepting it would read as a
    /// guarantee. Write a non-zero `runAsUser` on the container.
    #[serde(default, rename = "runAsNonRoot")]
    pub run_as_non_root: Option<serde_json::Value>,
    /// REFUSED: no destination for a supplementary group on a volume here.
    #[serde(default, rename = "fsGroup")]
    pub fs_group: Option<serde_json::Value>,
    /// REFUSED: follows `fsGroup`, which is refused.
    #[serde(default, rename = "fsGroupChangePolicy")]
    pub fs_group_change_policy: Option<serde_json::Value>,
    /// REFUSED: no destination.
    #[serde(default, rename = "supplementalGroups")]
    pub supplemental_groups: Option<serde_json::Value>,
    /// REFUSED at POD level: write it on the container's own `securityContext`,
    /// which carries `seLinuxOptions` and composes the context the engine
    /// writes to `setexeccon`. Pod level has no destination because the engine
    /// confines per container, not per pod.
    #[serde(default, rename = "seLinuxOptions")]
    pub se_linux_options: Option<serde_json::Value>,
    /// REFUSED here, and not yet anywhere: see `seLinuxOptions`.
    #[serde(default, rename = "seccompProfile")]
    pub seccomp_profile: Option<serde_json::Value>,
    /// REFUSED at POD level: write it on the container's own `securityContext`,
    /// which carries `appArmorProfile`. Pod level has no destination because
    /// the engine applies a profile per container.
    #[serde(default, rename = "appArmorProfile")]
    pub app_armor_profile: Option<serde_json::Value>,
    /// REFUSED: this engine runs Linux containers.
    #[serde(default, rename = "windowsOptions")]
    pub windows_options: Option<serde_json::Value>,
}

impl PodLevelSecurityContext {
    /// The first refused key this carries, in the spelling the author wrote,
    /// with what to write instead. `None` when only `sysctls` is set.
    pub fn refused(&self) -> Option<(&'static str, &'static str)> {
        let m: [(&Option<serde_json::Value>, &str, &str); 10] = [
            (
                &self.run_as_user,
                "runAsUser",
                "write it on the container's own `securityContext`",
            ),
            (
                &self.run_as_group,
                "runAsGroup",
                "write `runAsUser` on the container",
            ),
            (
                &self.run_as_non_root,
                "runAsNonRoot",
                "write a non-zero `runAsUser` on the container",
            ),
            (&self.fs_group, "fsGroup", "there is no destination for it"),
            (
                &self.fs_group_change_policy,
                "fsGroupChangePolicy",
                "there is no destination for it",
            ),
            (
                &self.supplemental_groups,
                "supplementalGroups",
                "there is no destination for it",
            ),
            (
                &self.se_linux_options,
                "seLinuxOptions",
                "write it on the container's own `securityContext`, which carries it",
            ),
            (
                &self.seccomp_profile,
                "seccompProfile",
                "no Pod field carries a seccomp profile yet",
            ),
            (
                &self.app_armor_profile,
                "appArmorProfile",
                "write it on the container's own `securityContext`, which carries it",
            ),
            (
                &self.windows_options,
                "windowsOptions",
                "this engine runs Linux containers",
            ),
        ];
        m.into_iter()
            .find(|(v, _, _)| v.is_some())
            .map(|(_, k, hint)| (k, hint))
    }
}

/// One kernel parameter, k8s' shape.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodSysctl {
    /// The parameter, e.g. `net.core.somaxconn`.
    pub name: String,
    /// Its value, as a string, because that is what the kernel takes.
    pub value: String,
}

/// One entry of `spec.containers[]`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodContainer {
    /// k8s member name. Absent → `c<i>` by position, the fallback
    /// `pod_member_run_opts` uses to build the container name `<pod>-<member>`;
    /// the reconciler has to reproduce it or every pod would diff against
    /// itself.
    #[serde(default)]
    pub name: Option<String>,
    pub image: String,
    /// k8s `command` — overrides the image ENTRYPOINT.
    #[serde(default)]
    pub command: Vec<String>,
    /// k8s `args` — overrides the image CMD.
    #[serde(default)]
    pub args: Vec<String>,
    /// k8s `workingDir` — the directory the process starts in (same as
    /// `container run -w`). Omitted: the image's own working directory, or `/`.
    // It used to be accepted, warned about as "not applied yet" and dropped, long
    // after `RunOpts.workdir` existed and compose used it.
    #[serde(default, rename = "workingDir")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub ports: Vec<PodPort>,
    #[serde(default)]
    pub env: Vec<PodEnvVar>,
    /// Every key of the named Secrets and Configs, as environment variables
    /// (`--secret`/`--config`). With the pod's `secretFiles`/`configFiles` they
    /// arrive as files instead, under `/run/secrets/` and `/run/config/`.
    #[serde(default, rename = "envFrom")]
    pub env_from: Vec<PodEnvFromSource>,
    #[serde(default, rename = "volumeMounts")]
    pub volume_mounts: Vec<PodVolumeMount>,
    #[serde(default)]
    pub resources: Option<PodResources>,
    /// Host devices, `/dev/x[:/dev/y]` or a CDI qualified name
    /// (`vendor.com/class=name`) — the same values `--device` takes.
    ///
    /// Kubernetes has no field for this: a device there comes from a device
    /// plugin, which this engine has no scheduler for. The name is not invented
    /// here either — it is the one the grouped form of `kind: Container`
    /// already uses (`limits.devices`), the Kind this one supersedes.
    #[serde(default)]
    pub devices: Vec<String>,
    /// `all` | `nvidia` | `dri` — the same values `--gpus` takes, resolved
    /// through CDI before anything is created.
    ///
    /// NOT a count. `resources.limits['nvidia.com/gpu']` is refused rather than
    /// mapped onto this, because this engine exposes ALL the host's GPUs or
    /// none: answering `nvidia.com/gpu: 1` with every GPU on a four-card host
    /// would grant more than the author declared.
    #[serde(default)]
    pub gpus: Option<String>,
    #[serde(default, rename = "securityContext")]
    pub security_context: Option<PodSecurityContext>,
    /// The engine's `--security-opt`: `seccomp=unconfined`,
    /// `seccomp=<profile.json>`, `apparmor=<profile>`,
    /// `no-new-privileges[=true|false]`.
    ///
    /// The ESCAPE HATCH, not the first choice. Everything Kubernetes can say
    /// has a k8s-shaped home above (`securityContext.appArmorProfile`,
    /// `.seccompProfile`, `.allowPrivilegeEscalation`), and those map onto this
    /// same list; this field is for what k8s has no words for. Both may be
    /// written, and a conflict between them is refused rather than resolved by
    /// precedence — see `merge_security_opts`.
    #[serde(default, rename = "securityOpt")]
    pub security_opt: Vec<String>,
    /// The engine's `--ulimit`, `<name>=<soft>[:<hard>]`.
    ///
    /// Kubernetes has NO field for this, by a long-standing design decision
    /// there, so there is no k8s shape to prefer and the engine's own spelling
    /// is the only one available. Per container because a ulimit is a property
    /// of a process, not of a namespace: unlike `networkAlias` or `netBps`,
    /// members of one pod can honestly differ.
    #[serde(default)]
    pub ulimit: Vec<String>,
    /// The engine's `--log-driver`. Per container, because each container's
    /// stdout is its own stream.
    #[serde(default, rename = "logDriver")]
    pub log_driver: Option<String>,
    /// `kind: Container`'s `envFile`, PARSED so it can be refused by name.
    ///
    /// It has no destination here and must not get one: `--env-file` is read
    /// with `host.read_file` from the NODE's filesystem at apply time, so a
    /// manifest carrying it applies on a node that happens to have the file and
    /// fails on one that does not — and no Kind describes that dependency, so
    /// nothing in the declared state can tell you which node is which. This
    /// engine's declarative answer already exists (`envFrom` with a
    /// `kind: Secret` or `kind: Config`), which is the same reason
    /// `valueFrom.*KeyRef` is refused.
    #[serde(default, rename = "envFile")]
    pub env_file: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)] // accepted; delonix decides tty by attach/detach
    pub tty: bool,
    /// The container's health check, in Kubernetes' own spelling (ADR-0127,
    /// owner decision of 2026-12-11): what a compose `healthcheck:` lowers to,
    /// and what `manifest convert --to k8s` copies unchanged. The engine runs it
    /// as the container's healthcheck ([`probe_to_health`]), so a Pod whose
    /// member declares one is ready when the member is healthy, not merely
    /// running.
    #[serde(
        default,
        rename = "readinessProbe",
        skip_serializing_if = "Option::is_none"
    )]
    pub readiness_probe: Option<PodProbe>,
}

/// A Kubernetes `Probe`, as far as this engine can run one.
///
/// The handler is one of `exec`, `httpGet` and `tcpSocket`; the timing fields
/// keep Kubernetes' names AND its defaults (`periodSeconds` 10, `timeoutSeconds`
/// 1, `failureThreshold` 3), because the field is Kubernetes' and a reader who
/// knows it expects those numbers. What the engine cannot honour — `grpc`, a
/// `host` other than the container, `HTTPS`, request headers, a
/// `successThreshold` other than 1, a probe-level grace — is refused by name in
/// [`probe_to_health`], never dropped; an unknown key is refused by serde.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PodProbe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<PodExecAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_get: Option<PodHttpGetAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_socket: Option<PodTcpSocketAction>,
    /// Accepted by the parser so the refusal can name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_grace_period_seconds: Option<u64>,
}

/// `readinessProbe.exec`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PodExecAction {
    #[serde(default)]
    pub command: Vec<String>,
}

/// `readinessProbe.httpGet`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PodHttpGetAction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A number. Kubernetes also takes a port NAME; this engine has no named
    /// ports to resolve it against, so a name is refused.
    pub port: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_headers: Option<serde_json::Value>,
}

/// `readinessProbe.tcpSocket`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PodTcpSocketAction {
    pub port: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// The engine's healthcheck for a member's `readinessProbe`.
///
/// `exec: {command: ["/bin/sh", "-c", X]}` becomes the shell form `X` — the
/// engine runs a shell-form check with `/bin/sh -c` inside the container, so the
/// two are the same process, and it is the form a compose `CMD-SHELL` test takes.
/// Any other `command` runs as that argv with no shell (the distroless case).
/// `httpGet`/`tcpSocket` become the engine's own network probe, which connects
/// to the container's loopback as a kubelet probe connects to the pod's IP.
///
/// `initialDelaySeconds` becomes the start period. The two differ in Kubernetes
/// (no probe runs before the delay; a failure during a start period does not
/// count), and both mean the same thing to a reader: failures before this many
/// seconds do not make the container unhealthy.
pub fn probe_to_health(owner: &str, p: &PodProbe) -> Result<crate::HealthConfig> {
    let refuse = |what: &str| {
        Err(Error::Invalid(format!(
            "container '{owner}': readinessProbe.{what} is not supported by this engine"
        )))
    };
    if p.grpc.is_some() {
        return refuse("grpc");
    }
    if p.success_threshold.is_some_and(|n| n != 1) {
        return refuse("successThreshold (only 1)");
    }
    if p.termination_grace_period_seconds.is_some() {
        return refuse("terminationGracePeriodSeconds (use the Pod's)");
    }
    let handlers = [
        p.exec.is_some(),
        p.http_get.is_some(),
        p.tcp_socket.is_some(),
    ];
    if handlers.iter().filter(|h| **h).count() != 1 {
        return Err(Error::Invalid(format!(
            "container '{owner}': readinessProbe needs exactly one of exec, httpGet and tcpSocket"
        )));
    }
    let port = |v: &serde_json::Value, at: &str| -> Result<u16> {
        v.as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "container '{owner}': readinessProbe.{at}.port must be a port number \
                     (a port name has nothing to resolve against here), got {v}"
                ))
            })
    };
    let mut health = crate::HealthConfig {
        cmd: String::new(),
        exec: Vec::new(),
        net: None,
        interval_secs: p.period_seconds.unwrap_or(10),
        timeout_secs: p.timeout_seconds.unwrap_or(1),
        retries: p.failure_threshold.unwrap_or(3),
        start_period_secs: p.initial_delay_seconds.unwrap_or(0),
    };
    for (what, n) in [
        ("periodSeconds", health.interval_secs),
        ("timeoutSeconds", health.timeout_secs),
        ("failureThreshold", u64::from(health.retries)),
    ] {
        if n == 0 {
            return Err(Error::Invalid(format!(
                "container '{owner}': readinessProbe.{what} must be at least 1"
            )));
        }
    }
    if let Some(e) = &p.exec {
        match e.command.as_slice() {
            [] => {
                return Err(Error::Invalid(format!(
                    "container '{owner}': readinessProbe.exec.command is empty"
                )))
            }
            [sh, c, script] if sh == "/bin/sh" && c == "-c" => health.cmd = script.clone(),
            argv => health.exec = argv.to_vec(),
        }
    } else if let Some(h) = &p.http_get {
        if h.host.is_some() {
            return refuse("httpGet.host (the probe connects to the container)");
        }
        if h.scheme.as_deref().is_some_and(|s| s != "HTTP") {
            return refuse("httpGet.scheme (only HTTP)");
        }
        if h.http_headers.is_some() {
            return refuse("httpGet.httpHeaders");
        }
        health.net = Some(crate::NetProbe {
            port: port(&h.port, "httpGet")?,
            http_path: Some(h.path.clone().unwrap_or_else(|| "/".to_string())),
        });
    } else if let Some(t) = &p.tcp_socket {
        if t.host.is_some() {
            return refuse("tcpSocket.host (the probe connects to the container)");
        }
        health.net = Some(crate::NetProbe {
            port: port(&t.port, "tcpSocket")?,
            http_path: None,
        });
    }
    Ok(health)
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodPort {
    #[serde(rename = "containerPort")]
    pub container_port: u16,
    #[serde(default, rename = "hostPort")]
    pub host_port: Option<u16>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default, rename = "hostIP")]
    pub host_ip: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodEnvVar {
    pub name: String,
    #[serde(default)]
    pub value: String,
    /// Kubernetes' indirect value (`secretKeyRef`, `configMapKeyRef`, `fieldRef`,
    /// `resourceFieldRef`). Parsed in order to be REFUSED, not honoured: this
    /// engine injects a WHOLE secret or config (`envFrom`), and has no per-key
    /// path to inject one value.
    ///
    /// Measured before it was parsed at all: `value` carries `#[serde(default)]`,
    /// so `{name: PW, valueFrom: {secretKeyRef: …}}` deserialized to
    /// `PW` with an EMPTY value and the container started with `PW=`. A password
    /// silently replaced by the empty string is the worst shape this failure can
    /// take — it is not a crash, the process starts, and it authenticates as
    /// nobody. Refusing names what to write instead.
    #[serde(default, rename = "valueFrom")]
    pub value_from: Option<PodEnvVarSource>,
}

/// Where Kubernetes takes an env var's value from. Every arm exists to be
/// parsed and then named in a refusal: this engine injects whole Secrets and
/// Configs, never one key of one into one variable, so there is no honest
/// mapping for any of the four. Each is documented because this text reaches an
/// editor, where saying «refused, write this instead» costs an author nothing
/// — and learning it from a container that started with an empty password
/// costs a great deal.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodEnvVarSource {
    /// One key of a Secret into this variable. REFUSED: write `envFrom` with a
    /// `secretRef` and every key of the Secret arrives, under its own name.
    #[serde(default, rename = "secretKeyRef")]
    pub secret_key_ref: Option<PodKeyRef>,
    /// One key of a ConfigMap into this variable. REFUSED: write `envFrom`
    /// with a `configRef` (or `configMapRef`) instead.
    #[serde(default, rename = "configMapKeyRef")]
    pub config_map_key_ref: Option<PodKeyRef>,
    /// A field of the Pod object itself (`metadata.name`, `status.podIP`, …).
    /// REFUSED: there is no API object here to read a field off.
    #[serde(default, rename = "fieldRef")]
    pub field_ref: Option<serde_json::Value>,
    /// A container resource limit as a value. REFUSED: write the number.
    #[serde(default, rename = "resourceFieldRef")]
    pub resource_field_ref: Option<serde_json::Value>,
}

impl PodEnvVarSource {
    /// The spelling the author wrote, for the refusal to quote back. `"valueFrom"`
    /// when the block is present but names none of the four — still refused,
    /// because an empty `valueFrom` sets nothing either.
    pub fn written_as(&self) -> &'static str {
        if self.secret_key_ref.is_some() {
            "valueFrom.secretKeyRef"
        } else if self.config_map_key_ref.is_some() {
            "valueFrom.configMapKeyRef"
        } else if self.field_ref.is_some() {
            "valueFrom.fieldRef"
        } else if self.resource_field_ref.is_some() {
            "valueFrom.resourceFieldRef"
        } else {
            "valueFrom"
        }
    }
}

/// `{name, key}` — one key of a Secret or a ConfigMap, in Kubernetes' spelling.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodKeyRef {
    /// The Secret or Config this key would come from.
    #[serde(default)]
    pub name: String,
    /// The key inside it. Read only so the refusal can quote it back.
    #[serde(default)]
    pub key: String,
}

/// One entry of `envFrom`: every key of a Secret or of a Config becomes an
/// environment variable. This is the shape Kubernetes uses for «the whole thing
/// as env», and it is exactly what this engine's `--secret`/`--config` do, so
/// the two meet without either bending.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodEnvFromSource {
    /// A `kind: Secret` of this node, by name.
    #[serde(default, rename = "secretRef")]
    pub secret_ref: Option<PodLocalObjectRef>,
    /// A `kind: Config` of this node, by name. Kubernetes calls it a ConfigMap;
    /// the delonix spelling `configRef` is accepted too, since the Kind here is
    /// `Config`.
    #[serde(default, rename = "configMapRef")]
    pub config_map_ref: Option<PodLocalObjectRef>,
    /// The same thing under the delonix spelling, because the Kind is
    /// `Config`, not `ConfigMap`. Writing either reaches the same place.
    #[serde(default, rename = "configRef")]
    pub config_ref: Option<PodLocalObjectRef>,
    /// Kubernetes prefixes every imported key with this. REFUSED rather than
    /// ignored: the variables would arrive under names the author did not ask
    /// for, and the application would read none of them.
    #[serde(default)]
    pub prefix: Option<String>,
}

/// `{name}` — Kubernetes' reference to an object in the same namespace.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodLocalObjectRef {
    /// The name of the `kind: Secret` or `kind: Config` on this node. Required:
    /// an entry that names nothing is refused rather than skipped.
    pub name: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodVolumeMount {
    pub name: String,
    #[serde(rename = "mountPath")]
    pub mount_path: String,
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
}

/// A pod's shared cgroup2 group, as the manifest spells it.
///
/// A mirror of [`crate::CgroupParent`] and not that type directly for the
/// reason `cmd::container::SpecCgroupParent` gives for the flat form: the
/// manifest speaks camelCase (`memoryMax`) and the persisted record keeps its
/// own field names, so one conversion at the boundary is cheaper than a rename
/// that breaks stored records.
#[derive(Debug, Deserialize, Serialize, Clone, schemars::JsonSchema)]
pub struct PodCgroupParent {
    /// Group directory name — a single, safe path segment.
    pub name: String,
    /// Aggregate memory ceiling for the whole pod (e.g. `1073741824`).
    #[serde(default, rename = "memoryMax", skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<String>,
    /// Aggregate CPU in cores, for the whole pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    /// Aggregate process ceiling for the whole pod.
    #[serde(default, rename = "pidsMax", skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<String>,
}

impl From<PodCgroupParent> for crate::CgroupParent {
    fn from(p: PodCgroupParent) -> Self {
        crate::CgroupParent {
            name: p.name,
            memory_max: p.memory_max,
            cpus: p.cpus,
            pids_max: p.pids_max,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodResources {
    #[serde(default)]
    pub limits: Option<PodResourceList>,
    #[serde(default)]
    #[allow(dead_code)] // requests are advisory; delonix enforces limits
    pub requests: Option<PodResourceList>,
    /// cgroup2 `cpu.weight` (1–10000). Kubernetes derives its shares from
    /// `requests.cpu` and has no field for the weight itself; the name is the
    /// one the grouped form of `kind: Container` already uses.
    #[serde(default, rename = "cpuWeight")]
    pub cpu_weight: Option<String>,
    /// cgroup2 `cpuset.cpus` (`0-3`, `0,2`). Kubernetes places this with a node
    /// policy, not with a field on the pod.
    #[serde(default)]
    pub cpuset: Option<String>,
    /// cgroup2 `io.weight` (1–10000).
    #[serde(default, rename = "ioWeight")]
    pub io_weight: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodResourceList {
    #[serde(default)]
    pub cpu: Option<String>,
    #[serde(default)]
    pub memory: Option<String>,
    /// Every OTHER resource name, captured so it can be refused by name.
    ///
    /// Measured before this field existed, on a `kind: Pod` asking for a GPU
    /// the canonical Kubernetes way:
    ///
    /// ```text
    /// stack validate: OK — 1 document(s), all references resolved
    /// # and the dry-run's materialized spec:
    /// resources:
    ///   limits:
    ///     cpu: '2'
    ///     memory: 4Gi
    /// ```
    ///
    /// `nvidia.com/gpu: 1` and `ephemeral-storage: 10Gi` were gone: this is a
    /// struct, not `deny_unknown_fields`, so serde dropped them, and the
    /// validator walks `spec.containers[]` keys but never into `resources`. A
    /// training workload ran on the CPU with nothing red anywhere, and the
    /// dry-run printed the truncated spec back as if it were what was written.
    ///
    /// The value is a [`serde_json::Value`] because a quantity is a number as
    /// often as a string, and refusing it must not depend on which; the same
    /// shape the refused `runAsUser` arm of [`PodLevelSecurityContext`] uses.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodSecurityContext {
    #[serde(default)]
    pub privileged: bool,
    #[serde(default, rename = "runAsUser")]
    pub run_as_user: Option<i64>,
    /// k8s `runAsGroup`: the primary group, composed with `runAsUser` into the
    /// engine's `uid:gid`. Refused alone — the engine's user takes a group only
    /// after a user, and a group that silently fell back to the image's would
    /// read as applied (ADR-0123: what a flat `user: "101:101"` becomes).
    #[serde(default, rename = "runAsGroup")]
    pub run_as_group: Option<i64>,
    #[serde(default, rename = "readOnlyRootFilesystem")]
    pub read_only_root_filesystem: bool,
    #[serde(default)]
    pub capabilities: Option<PodCapabilities>,
    /// k8s `appArmorProfile`. The engine takes a PROFILE NAME (with
    /// `unconfined` special), which is what k8s' `Localhost` and `Unconfined`
    /// each name exactly — so this maps rather than approximates.
    #[serde(default, rename = "appArmorProfile")]
    pub app_armor_profile: Option<PodAppArmorProfile>,
    /// k8s `seLinuxOptions`. The engine takes a COMPLETE context string, which
    /// it writes to `setexeccon`; k8s' four parts compose exactly that.
    #[serde(default, rename = "seLinuxOptions")]
    pub se_linux_options: Option<PodSeLinuxOptions>,
    /// k8s `allowPrivilegeEscalation` → the engine's
    /// `--security-opt no-new-privileges=<!value>`.
    ///
    /// Measured before wiring it: the validator said this key «is not honoured
    /// by this engine and is IGNORED», which was FALSE — the engine has had the
    /// mechanism all along. What the engine does is
    /// `no_new_privs.unwrap_or(true)`, so NO_NEW_PRIVS is already on by default
    /// and the two directions were not symmetric:
    ///
    ///   * `false` (the hardening line of the restricted Pod Security Standard)
    ///     was ALREADY the behaviour, so nothing was unsafe — but the warning
    ///     told the author their hardening request had been dropped, which makes
    ///     a secure manifest read as an insecure one.
    ///   * `true` was ignored, leaving the container STRICTER than it asked.
    ///     Safe, and still a silent divergence: a workload that legitimately
    ///     needs setuid (`ping`, `sudo`) asked for it, did not get it, and
    ///     failed later with EPERM with nothing pointing back at the manifest.
    #[serde(default, rename = "allowPrivilegeEscalation")]
    pub allow_privilege_escalation: Option<bool>,
    /// k8s `seccompProfile` → `--security-opt seccomp=…`.
    ///
    /// This is the field the pod-level refusal was waiting for: it said «no Pod
    /// field carries a seccomp profile yet».
    #[serde(default, rename = "seccompProfile")]
    pub seccomp_profile: Option<PodSeccompProfile>,
}

/// The `containers[].securityContext` keys that have a destination.
///
/// ONE list, public so the validator names exactly the keys the mapping
/// honours. It used to keep a hand-written copy of its own, which is how
/// `appArmorProfile` and `seLinuxOptions` could be wired here while the
/// validator still called them unhonoured — a test below ties the two together.
pub const POD_SECURITY_CONTEXT_FIELDS: &[&str] = &[
    "privileged",
    "runAsUser",
    "runAsGroup",
    "readOnlyRootFilesystem",
    "capabilities",
    "appArmorProfile",
    "seLinuxOptions",
    "allowPrivilegeEscalation",
    "seccompProfile",
];

/// k8s' `seccompProfile`: a `type` and, for `Localhost`, the profile's path.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodSeccompProfile {
    /// `RuntimeDefault`, `Unconfined` or `Localhost`. Anything else is refused
    /// by name — a typo'd `Unconfied` would otherwise read as if it had
    /// loosened seccomp while silently leaving the default filter on, or the
    /// reverse, and neither is a guess worth making about a syscall filter.
    #[serde(rename = "type")]
    pub kind: String,
    /// Required by `Localhost` and refused with any other `type`, as in k8s.
    #[serde(default, rename = "localhostProfile")]
    pub localhost_profile: Option<String>,
}

impl PodSeccompProfile {
    /// The engine's `--security-opt seccomp=` value, or `None` when the request
    /// IS the engine's default and needs no flag.
    pub fn to_engine(&self, owner: &str) -> Result<Option<String>> {
        match self.kind.as_str() {
            // The engine already installs a filter unless `--privileged`, so
            // RuntimeDefault is what happens with no flag at all. Emitting one
            // would be a different statement, not a clearer one.
            "RuntimeDefault" => {
                self.refuse_profile("RuntimeDefault", owner)?;
                Ok(None)
            }
            "Unconfined" => {
                self.refuse_profile("Unconfined", owner)?;
                Ok(Some("seccomp=unconfined".into()))
            }
            // Refused for the same reason as `envFile`, and this one is worse:
            // `--security-opt seccomp=<path>` reads the profile from the NODE's
            // filesystem, so the manifest would silently grant a DIFFERENT
            // syscall policy on a node with a different file at that path — or
            // fail where the file is absent. Kubernetes resolves it under the
            // kubelet's own seccomp directory, which this engine has no
            // equivalent of, so there is nothing to map it onto.
            "Localhost" => Err(Error::Invalid(format!(
                "container '{owner}': securityContext.seccompProfile.type 'Localhost' is \
                 refused — the profile would be read from THIS node's filesystem at apply time, \
                 so the same manifest would mean a different syscall policy on another node. \
                 Use 'RuntimeDefault' (the engine's own filter) or 'Unconfined'"
            ))),
            other => Err(Error::Invalid(format!(
                "container '{owner}': securityContext.seccompProfile.type '{other}' is not a \
                 Kubernetes seccomp type — expected 'RuntimeDefault', 'Unconfined' or \
                 'Localhost'"
            ))),
        }
    }

    /// `localhostProfile` with any `type` but `Localhost` is refused, not
    /// ignored: it is the only part of the request that says WHICH profile, so
    /// dropping it would confine by something other than what was written.
    fn refuse_profile(&self, kind: &str, owner: &str) -> Result<()> {
        if self.localhost_profile.is_some() {
            return Err(Error::Invalid(format!(
                "container '{owner}': securityContext.seccompProfile.localhostProfile is \
                 only valid with type 'Localhost', not '{kind}'"
            )));
        }
        Ok(())
    }
}

/// k8s' `appArmorProfile`: a `type` and, for `Localhost`, the profile's name.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodAppArmorProfile {
    /// `Unconfined`, `RuntimeDefault` or `Localhost`. Anything else is refused
    /// by name rather than treated as a profile: a typo'd `Localhsot` would
    /// otherwise confine nothing while reading as if it confined something.
    #[serde(rename = "type")]
    pub kind: String,
    /// The profile loaded on this node, required by `Localhost` and refused
    /// with any other `type` — which is also what Kubernetes itself does.
    #[serde(default, rename = "localhostProfile")]
    pub localhost_profile: Option<String>,
}

impl PodAppArmorProfile {
    /// The engine's `--apparmor` value, or `None` for `RuntimeDefault`.
    ///
    /// `RuntimeDefault` IS what omitting the field already means here: the
    /// runtime's own profile is applied when nothing asks otherwise. It is
    /// accepted, and changes nothing, so a spec written for Kubernetes loads
    /// unchanged instead of being refused over a word that agrees with us.
    pub fn to_engine(&self, owner: &str) -> Result<Option<String>> {
        let refuse = |why: String| Err(Error::Invalid(format!("'{owner}': {why}")));
        match self.kind.as_str() {
            "Localhost" => match self.localhost_profile.as_deref() {
                Some(p) if !p.trim().is_empty() => Ok(Some(p.to_string())),
                _ => refuse(
                    "securityContext.appArmorProfile.type is `Localhost` but no \
                     `localhostProfile` names the profile to apply. Name the profile loaded \
                     on this node, or write `type: Unconfined`"
                        .to_string(),
                ),
            },
            "Unconfined" | "RuntimeDefault" if self.localhost_profile.is_some() => refuse(format!(
                "securityContext.appArmorProfile.localhostProfile is set while `type` is \
                 `{}` — it belongs only to `type: Localhost`, and accepting it here would \
                 name a profile that is never applied",
                self.kind
            )),
            "Unconfined" => Ok(Some("unconfined".to_string())),
            "RuntimeDefault" => Ok(None),
            other => refuse(format!(
                "securityContext.appArmorProfile.type `{other}` is not one this engine \
                 knows: write `Unconfined`, `RuntimeDefault` or `Localhost` (with a \
                 `localhostProfile`)"
            )),
        }
    }
}

/// k8s' `seLinuxOptions`: the four parts of an SELinux context.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodSeLinuxOptions {
    /// The SELinux user, e.g. `system_u`.
    #[serde(default)]
    pub user: Option<String>,
    /// The role, e.g. `system_r`.
    #[serde(default)]
    pub role: Option<String>,
    /// The type, e.g. `container_t`.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    /// The level, e.g. `s0:c1,c2` — the MCS categories that separate one
    /// container from another.
    #[serde(default)]
    pub level: Option<String>,
}

impl PodSeLinuxOptions {
    /// The composed `user:role:type:level` the engine writes to `setexeccon`.
    ///
    /// All four are REQUIRED here, and a partial set is refused rather than
    /// composed with gaps. Kubernetes lets you give only `level` and leaves the
    /// rest to the runtime's defaults; this engine has none — it writes the
    /// string it is given straight to `/proc/thread-self/attr/exec`. Composing
    /// `::container_t:` would fail with `setexeccon(): EINVAL` at container
    /// start, far from the file that wrote it, and (per `apply_selinux`'s own
    /// doc) falling back to the engine's inherited context instead would be a
    /// silent loss of the MCS separation between containers.
    pub fn to_context(&self, owner: &str) -> Result<String> {
        let parts = [
            ("user", &self.user),
            ("role", &self.role),
            ("type", &self.kind),
            ("level", &self.level),
        ];
        let missing: Vec<&str> = parts
            .iter()
            .filter(|(_, v)| v.as_deref().is_none_or(|s| s.trim().is_empty()))
            .map(|(k, _)| *k)
            .collect();
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "'{owner}': securityContext.seLinuxOptions is missing {} — all four of \
                 user/role/type/level are required here, because this engine writes the \
                 composed context to `setexeccon` and has no runtime defaults to fill the \
                 gaps with. Kubernetes lets you give only `level`; here that would fail at \
                 container start, or silently lose the MCS separation between containers",
                missing.join(", ")
            )));
        }
        Ok(parts
            .iter()
            .map(|(_, v)| v.as_deref().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(":"))
    }
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodCapabilities {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub drop: Vec<String>,
}

/// One entry of the Pod-level `spec.volumes[]` (referenced by `volumeMounts`).
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodVolume {
    pub name: String,
    #[serde(default, rename = "hostPath")]
    pub host_path: Option<PodHostPath>,
    #[serde(default, rename = "emptyDir")]
    pub empty_dir: Option<PodEmptyDir>,
    #[serde(default, rename = "persistentVolumeClaim")]
    pub pvc: Option<PodPvc>,
    /// delonix extension: a named `Volume`/`Storage` directly by source string.
    #[serde(default)]
    pub source: Option<String>,
    /// Kubernetes' secret volume. Parsed only to be REFUSED by name: there,
    /// the author chooses the mount path, and this engine fixes it at
    /// `/run/secrets/`. Honouring the key while ignoring the path is how a
    /// container gets an empty directory where its credentials belong. Write
    /// `envFrom` with the pod's `secretFiles: true` instead.
    #[serde(default)]
    pub secret: Option<serde_json::Value>,
    /// Kubernetes' ConfigMap volume. Refused the same way, for the same
    /// reason: write `envFrom` with the pod's `configFiles: true`.
    #[serde(default, rename = "configMap")]
    pub config_map: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodHostPath {
    pub path: String,
}
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodEmptyDir {
    // Internal note (deliberately `//` and not `///`): a doc-comment here is
    // published as `description` in `docs/schema/v1/delonix.json` and is the text
    // the manifest author's IDE shows. User surface, therefore — EN and about the
    // BEHAVIOUR, never about the internals. The gate
    // `the_published_schema_is_up_to_date_with_the_code` caught it in the first version,
    // which had a PT note here about `#[allow(dead_code)]`.
    //
    // The field was `#[allow(dead_code)]` — that is how an accepted-and-ignored
    // field slips by unnoticed: `warn_unknown_fields` lets it in because it is in
    // the schema, and nobody reads it. It is now read in `pod_to_run_opts`, to warn.
    /// `""` (default) or `"Memory"`. Mounted by one container of the pod, an
    /// `emptyDir` is a tmpfs (host RAM) whatever this says, and a manifest that omits
    /// it gets a warning: Kubernetes would use the node's disk. Mounted by two or
    /// more, it is one directory on the node's disk, removed with the pod;
    /// `Memory` is refused there.
    #[serde(default)]
    pub medium: Option<String>,
}
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PodPvc {
    #[serde(rename = "claimName")]
    pub claim_name: String,
}

/// Top-level field names accepted in a Pod-shaped `spec` (for the unknown-field warning).
pub const POD_SPEC_FIELDS: &[&str] = &[
    "containers",
    "initContainers",
    "volumes",
    "network",
    "restartPolicy",
    "hostname",
    "expose",
    "detach",
    "secretFiles",
    "configFiles",
    "shareProcessNamespace",
    "hostAliases",
    "hostPID",
    "hostIPC",
    "hostUsers",
    "cgroupParent",
    "securityContext",
    "networkAlias",
    "knows",
    "netBps",
    "netBurst",
    "terminationGracePeriodSeconds",
    "nodeSelector",
    "tolerations",
    // ADR-0127: what a compose `depends_on:` lowers to.
    "dependsOn",
];

/// Keys accepted in one `spec.containers[]` entry. Anything else (`livenessProbe`,
/// `readinessProbe`, `startupProbe`, `lifecycle`, a typo) has no effect in this
/// engine, so it is refused instead of silently dropped.
pub const POD_CONTAINER_FIELDS: &[&str] = &[
    "name",
    "image",
    "command",
    "args",
    "workingDir",
    "ports",
    "env",
    "envFrom",
    "volumeMounts",
    "resources",
    "devices",
    "gpus",
    "securityContext",
    "securityOpt",
    "ulimit",
    "logDriver",
    // Listed so the validator names it in a REFUSAL instead of calling it a
    // typo: the spelling is right, the field simply has no destination here.
    "envFile",
    "tty",
    // ADR-0127: what a compose `healthcheck:` lowers to.
    "readinessProbe",
];

/// What to write instead of a resource name this engine cannot enforce.
///
/// Public so the validator says the same sentence as the apply: the validator
/// does not run the mapping, so the two would otherwise drift into giving
/// different advice about the same key.
///
/// A name it cannot enforce is REFUSED and not approximated. `nvidia.com/gpu`
/// is the case that matters: Kubernetes means «this many devices, exclusively»
/// and this engine exposes all of the host's GPUs or none (`--gpus` takes
/// `all`/`nvidia`/`dri`, never a count), so answering `nvidia.com/gpu: 1` with
/// four cards would grant more than the author declared. The destination is
/// real — `containers[].gpus`, or the device's CDI qualified name under
/// `containers[].devices` to name one card exactly.
pub fn unenforceable_resource_advice(name: &str) -> &'static str {
    if name.ends_with("/gpu") || name.ends_with("/gpu.shared") {
        "write `gpus: nvidia` on the container for every GPU on the host, or name \
         one card by its CDI qualified name under `devices:` — this engine has no \
         device-count scheduler"
    } else if name == "ephemeral-storage" {
        "nothing: this engine does not meter a container's writable layer, so a \
         limit written here would never be enforced"
    } else if name.starts_with("hugepages-") {
        "nothing: hugepages are not plumbed through this engine"
    } else {
        "only `cpu` and `memory` are enforced here; the delonix keys (`cpuWeight`, \
         `cpuset`, `ioWeight`) sit beside `limits`, not inside it"
    }
}

fn refuse_unknown_resources(owner: &str, block: &str, list: &PodResourceList) -> Result<()> {
    // The FIRST unenforceable name, not a loop over all of them: one refusal
    // stops the apply, and `validate` is what lists every key at once.
    if let Some(name) = list.extra.keys().next() {
        return Err(Error::Invalid(format!(
            "'{owner}': resources.{block} asks for '{name}', which this engine cannot \
             enforce, so it is refused instead of dropped — {}",
            unenforceable_resource_advice(name)
        )));
    }
    Ok(())
}

/// k8s CPU quantity → docker-style core count: `"500m"` → `"0.5"`, `"2"` → `"2"`.
pub fn cpu_quantity_to_cores(q: &str) -> String {
    if let Some(m) = q.strip_suffix('m') {
        if let Ok(milli) = m.trim().parse::<f64>() {
            return format!("{}", milli / 1000.0);
        }
    }
    q.trim().to_string()
}

/// Normalizes a Pod-shaped spec (k8s-like) into the flat [`RunOpts`]. `kind:
/// Container` accepts exactly one container (multi-container is `kind: Pod` — see
/// `cmd::pod`); the per-container mapping lives in [`container_to_run_opts`].
pub fn pod_to_run_opts(
    name: &str,
    namespace: Option<String>,
    pod: PodSpec,
    notices: &mut Vec<Notice>,
) -> Result<RunOpts> {
    if pod.containers.is_empty() {
        return Err(Error::Invalid(format!(
            "Container '{name}': spec.containers is empty"
        )));
    }
    if pod.containers.len() > 1 {
        return Err(Error::Invalid(format!(
            "Container '{name}': a `kind: Container` runs a single container — use `kind: Pod` for {} containers sharing a namespace",
            pod.containers.len()
        )));
    }
    if !pod.init_containers.is_empty() {
        return Err(Error::Invalid(format!(
            "Container '{name}': `initContainers` run before a pod's containers — use `kind: Pod` (ADR-0123)"
        )));
    }
    if !pod.node_selector.is_empty() || !pod.tolerations.is_empty() {
        return Err(Error::Invalid(format!(
            "Container '{name}': `nodeSelector` and `tolerations` place a pod — use `kind: Pod` (ADR-0123)"
        )));
    }
    let iso = pod_isolation(name, &pod)?;
    // Taken before `pod.containers` is consumed. One group for the pod, so one
    // ceiling: with a single member the aggregate and the member's own are the
    // same thing, which is why this shape also reads right on a `kind:
    // Container`.
    let cgroup_parent = pod.cgroup_parent.clone().map(Into::into);
    // Read before `pod.containers` is consumed, like `cgroup_parent` above.
    let netns = PodNetns::read(name, &pod)?;
    let grace = pod.termination_grace_period_seconds;
    let c = pod.containers.into_iter().next().unwrap();
    let add_host = pod_add_host(&pod.host_aliases)?;
    let mut opts = container_to_run_opts(
        name,
        namespace,
        c,
        &pod.volumes,
        pod.network,
        &pod.restart_policy,
        pod.hostname,
        pod.expose,
        pod.detach,
        pod.secret_files,
        pod.config_files,
        notices,
    )?;
    opts.add_host = add_host;
    opts.stop_timeout = grace;
    iso.apply(&mut opts);
    opts.cgroup_parent = cgroup_parent;
    // Here the rate CAN ride on the `RunOpts`: this shape is one container on
    // its own netns with its own veth, so `preflight` judges it exactly as it
    // judges the flat `kind: Container`'s `netBps` — including the refusal when
    // the network is `host`/`none`. The flat shape had these four from the
    // start and the k8s shape silently did not, which is the same split
    // `hostAliases` was wired to close.
    netns.apply(&mut opts);
    if let Some((bps, burst)) = netns.rate {
        opts.net_bps = Some(bps);
        opts.net_burst = burst;
    }
    Ok(opts)
}

/// The pod's netns-level network facts: the DNS alias list, the directed-DNS
/// allowlist, and the bandwidth cap.
///
/// Resolved ONCE per pod and in ONE place, for the reason [`PodIsolation`]
/// gives: the single-container shape (`kind: Container` in k8s form) and the
/// multi-member `kind: Pod` take different routes to the engine, and every time
/// those two routes each grew their own copy of a pod-level fact they drifted —
/// `hostAliases` is the case this repo already paid for.
///
/// The cap is NOT part of what [`PodNetns::apply`] writes: on a `kind: Pod` it
/// has to reach the pod's own veth, which no member's `RunOpts` can address.
/// `cmd::pod` reads [`PodNetns::rate`] for that.
pub struct PodNetns {
    pub network_alias: Vec<String>,
    /// `None` = unrestricted, `Some([])` = resolves nothing, else the allowlist.
    pub knows: Option<Vec<String>>,
    /// `(bps, burst)`, already checked for the burst-without-bps case.
    pub rate: Option<(String, Option<String>)>,
}

impl PodNetns {
    /// Carries onto one member everything a member CAN carry. The rate is
    /// deliberately absent — see the struct's doc.
    pub fn apply(&self, opts: &mut RunOpts) {
        opts.network_alias = self.network_alias.clone();
        match &self.knows {
            // An explicit empty list is the engine's `--knows-none`, which is a
            // separate flag there because `RunOpts.knows` is a bare `Vec` and
            // could not otherwise say «nothing» as opposed to «anything».
            Some(list) if list.is_empty() => opts.knows_none = true,
            Some(list) => opts.knows = list.clone(),
            None => {}
        }
    }
}

impl PodNetns {
    /// Reads the pod's netns-level network fields, refusing a burst with no rate.
    ///
    /// An associated function and not a free one because `pod_member_run_opts`
    /// already binds the name `pod_netns` to the netns STRING, and two different
    /// things answering to one name in the same module is how a later reader picks
    /// the wrong one.
    pub fn read(name: &str, pod: &PodSpec) -> Result<PodNetns> {
        // Same rule as the engine's `--net-burst`, refused here as well as in
        // `preflight` because a `kind: Pod` never reaches that check: its rate is
        // applied to the pod's veth by `cmd::pod`, not through a member's `RunOpts`.
        // Without this, `netBurst` alone would be read, dropped and never mentioned.
        if pod.net_burst.is_some() && pod.net_bps.is_none() {
            return Err(Error::Invalid(format!(
                "Pod '{name}': spec.netBurst only makes sense together with spec.netBps — a burst \
             allowance with no rate to burst above it does nothing"
            )));
        }
        Ok(PodNetns {
            network_alias: pod.network_alias.clone(),
            knows: pod.knows.clone(),
            rate: pod.net_bps.clone().map(|bps| (bps, pod.net_burst.clone())),
        })
    }
}

/// Joins the `--security-opt` list the author wrote with the one the k8s-shaped
/// keys imply, refusing a disagreement instead of letting one win.
///
/// There is no honest precedence to pick. Both shapes are first-class here, so
/// `allowPrivilegeEscalation: true` next to `securityOpt: [no-new-privileges]`
/// is two opposite instructions about the same bit, and honouring either one
/// silently makes the other line a lie the author can read in their own file.
fn merge_security_opts(
    owner: &str,
    written: &[String],
    derived: Vec<String>,
) -> Result<Vec<String>> {
    // `no-new-privileges` with no `=` is the engine's `=true` (see `app::run`),
    // so the bare and the explicit spelling must compare equal, or a manifest
    // that writes the short form would be refused for agreeing with itself.
    let split = |o: &str| -> (String, String) {
        match o.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (o.to_string(), "true".to_string()),
        }
    };
    let mut out = written.to_vec();
    for d in derived {
        let (dk, dv) = split(&d);
        if let Some(w) = written.iter().find(|w| split(w).0 == dk) {
            if split(w).1 != dv {
                return Err(Error::Invalid(format!(
                    "container '{owner}': securityOpt '{w}' and the securityContext key \
                     that maps to '{d}' ask for opposite things about '{dk}' — write one or \
                     the other, not both"
                )));
            }
            continue;
        }
        out.push(d);
    }
    Ok(out)
}

/// The pod-level isolation facts, resolved ONCE per pod and then carried on
/// every member's `RunOpts` — like `shareProcessNamespace` and `hostAliases`
/// above it. Resolved in one place so the single-container shape
/// (`kind: Container`/`Application` with one container) and the multi-member
/// `kind: Pod` cannot drift apart, which is the bug `hostAliases` was wired to
/// close.
pub struct PodIsolation {
    pub host_pid: bool,
    pub host_ipc: bool,
    pub userns: bool,
    pub no_userns: bool,
    pub sysctl: Vec<String>,
}

/// Reads `hostPID`, `hostIPC`, `hostUsers` and the pod-level `securityContext`,
/// refusing every key of the last one that has no destination.
///
/// `hostUsers` is inverted on purpose, and the inversion is the whole reason
/// this is a function with a doc instead of three assignments:
///   * omitted  → neither flag set; the engine decides (and in ROOTLESS it
///     always gets a user namespace, because that is what grants the privileges
///     the other namespaces need).
///   * `false`  → `userns`: the pod wants a user namespace of its own, which is
///     what `kind: Container`'s `userns: true` asks for.
///   * `true`   → `no_userns`: share the host's. In rootless the engine refuses
///     this with its own measured message («can only fail with EPERM») rather
///     than pretending, which is the right answer to give and the reason this
///     maps the value instead of dropping it.
pub fn pod_isolation(owner: &str, pod: &PodSpec) -> Result<PodIsolation> {
    let mut sysctl = Vec::new();
    if let Some(sc) = &pod.security_context {
        if let Some((key, hint)) = sc.refused() {
            return Err(Error::Invalid(format!(
                "'{owner}': spec.securityContext.{key} is not honoured by this \
                 engine, and is refused rather than ignored — {hint}. Only \
                 `sysctls` has a destination at pod level; `privileged`, \
                 `runAsUser` and the capabilities go on the container's own \
                 `securityContext`"
            )));
        }
        for s in &sc.sysctls {
            if s.name.trim().is_empty() {
                return Err(Error::Invalid(format!(
                    "'{owner}': a spec.securityContext.sysctls entry has an empty `name`"
                )));
            }
            sysctl.push(format!("{}={}", s.name, s.value));
        }
    }
    Ok(PodIsolation {
        host_pid: pod.host_pid,
        host_ipc: pod.host_ipc,
        userns: pod.host_users == Some(false),
        no_userns: pod.host_users == Some(true),
        sysctl,
    })
}

impl PodIsolation {
    /// Stamps the facts onto one member's `RunOpts`.
    pub fn apply(&self, opts: &mut RunOpts) {
        opts.host_pid = self.host_pid;
        opts.host_ipc = self.host_ipc;
        opts.userns = self.userns;
        opts.no_userns = self.no_userns;
        opts.sysctl.extend(self.sysctl.iter().cloned());
    }
}

/// `hostAliases` (k8s) → `--add-host` (docker), validated. Shared by the
/// `kind: Container` pod shape and by each member of a `kind: Pod`, so the two
/// shapes cannot diverge.
pub fn pod_add_host(aliases: &[HostAlias]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for a in aliases {
        out.extend(a.to_add_host().map_err(Error::Invalid)?);
    }
    Ok(out)
}

/// Builds the [`RunOpts`] for EACH container of a `kind: Pod`, wired to the shared
/// pod netns `pod_netns` (via `--pod`) and labelled for membership
/// (`delonix.io/pod=<name>`). All containers share the pod's network (same IP,
/// localhost between them) and hostname. Reuses [`container_to_run_opts`] so the
/// k8s→docker mapping is identical to the single-container path.
pub fn pod_member_run_opts(
    pod_name: &str,
    namespace: Option<String>,
    pod: PodSpec,
    pod_netns: &str,
    notices: &mut Vec<Notice>,
) -> Result<Vec<RunOpts>> {
    if pod.containers.is_empty() {
        return Err(Error::Invalid(format!(
            "Pod '{pod_name}': spec.containers is empty"
        )));
    }
    let hostname = pod.hostname.clone().unwrap_or_else(|| pod_name.to_string());
    // k8s `shareProcessNamespace`: a pod-level fact, read before the loop
    // consumes `pod`. Carried on EVERY member's `RunOpts`; the member join only
    // takes effect once `cmd::pod` has filled in `pod_infra_pid` (the head
    // member, which holds the shared PID namespace, gets none and keeps its
    // own).
    let share_process_namespace = pod.share_process_namespace;
    // The pod's, read before `pod.containers` is consumed below.
    let (secret_files, config_files) = (pod.secret_files, pod.config_files);
    // Refused ONCE for the pod, not once per member: the same spec would
    // otherwise produce the same error as many times as it has containers.
    let iso = pod_isolation(pod_name, &pod)?;
    check_tolerations(pod_name, &pod.tolerations)?;
    // The members share the netns, so they also share the pod's `/etc/hosts`
    // entries — but each has its own rootfs, so they must be written into every
    // one.
    let add_host = pod_add_host(&pod.host_aliases)?;
    // One group for the WHOLE pod: every member names the same directory, so
    // the ceilings are the pod's aggregate and not N copies of a per-container
    // limit. Resolved once, cloned per member.
    let cgroup_parent: Option<crate::CgroupParent> = pod.cgroup_parent.clone().map(Into::into);
    // The pod's netns facts, read once before the loop consumes `pod`. Only
    // what a member can carry is applied here; the bandwidth cap belongs to the
    // pod's own veth and is `cmd::pod`'s to apply, because a member's network
    // is `host` and `preflight` rightly refuses a rate there.
    let netns = PodNetns::read(pod_name, &pod)?;
    // One grace for the pod, carried by every member (ADR-0123 D2).
    let grace = pod.termination_grace_period_seconds;
    let mut out = Vec::with_capacity(pod.containers.len());
    for (i, c) in pod.containers.into_iter().enumerate() {
        let member = c.name.clone().unwrap_or_else(|| format!("c{i}"));
        let cname = format!("{pod_name}-{member}");
        // `network = "host"`: irrelevant here — the `pod` field makes the
        // container JOIN the pod's shared netns regardless (see `cmd_run`).
        let mut opts = container_to_run_opts(
            &cname,
            namespace.clone(),
            c,
            &pod.volumes,
            "host".to_string(),
            &pod.restart_policy,
            Some(hostname.clone()),
            None,
            true,
            secret_files,
            config_files,
            notices,
        )?;
        opts.pod = Some(pod_netns.to_string());
        opts.pod_shared_pid = share_process_namespace;
        opts.add_host = add_host.clone();
        opts.stop_timeout = grace;
        iso.apply(&mut opts);
        opts.cgroup_parent = cgroup_parent.clone();
        netns.apply(&mut opts);
        opts.labels.push(format!("delonix.io/pod={pod_name}"));
        opts.labels
            .push(format!("delonix.io/pod-role=app.{member}"));
        // The member's position in `spec.containers`. Nothing else carries it —
        // the container record keeps only the `<pod>-<member>` name — and
        // without it «the pod's first member» resolved to whatever `read_dir`
        // returned first (ACH-011). See `pod::POD_INDEX_LABEL`.
        opts.labels.push(format!("{}={i}", POD_INDEX_LABEL));
        out.push(opts);
    }
    Ok(out)
}

/// The label an init container carries instead of `delonix.io/pod`: it names
/// the pod it ran for without ever counting as one of its members.
pub const POD_INIT_LABEL: &str = "delonix.io/pod-init";

/// The `RunOpts` of a pod's `initContainers` (ADR-0123 D2), in order. Each is
/// `<pod>-init-<name>`, joins the pod's netns, mounts the pod's volumes, is
/// never restarted, and carries [`POD_INIT_LABEL`] rather than the member
/// label, so a pod is never mistaken for running because an init container is.
/// `inits` is taken by value because `PodContainer` is moved into each
/// `RunOpts`; the rest of the pod is only read.
pub fn pod_init_run_opts(
    pod_name: &str,
    namespace: Option<String>,
    inits: Vec<PodContainer>,
    pod: &PodSpec,
    pod_netns: &str,
    notices: &mut Vec<Notice>,
) -> Result<Vec<RunOpts>> {
    if inits.is_empty() {
        return Ok(Vec::new());
    }
    let hostname = pod.hostname.clone().unwrap_or_else(|| pod_name.to_string());
    let iso = pod_isolation(pod_name, pod)?;
    let add_host = pod_add_host(&pod.host_aliases)?;
    let cgroup_parent: Option<crate::CgroupParent> = pod.cgroup_parent.clone().map(Into::into);
    let mut out = Vec::with_capacity(inits.len());
    for (i, c) in inits.into_iter().enumerate() {
        let member = c.name.clone().unwrap_or_else(|| format!("init{i}"));
        let cname = format!("{pod_name}-init-{member}");
        // Kubernetes refuses a probe on an init container: it runs to completion,
        // and there is nothing to be ready for while the pod waits on it.
        if c.readiness_probe.is_some() {
            return Err(Error::Invalid(format!(
                "Pod '{pod_name}': initContainers[{i}] ('{member}') declares a readinessProbe — \
                 an init container runs to completion and is never ready; move the probe to a \
                 member of `containers`"
            )));
        }
        let mut opts = container_to_run_opts(
            &cname,
            namespace.clone(),
            c,
            &pod.volumes,
            "host".to_string(),
            "no",
            Some(hostname.clone()),
            None,
            true,
            pod.secret_files,
            pod.config_files,
            notices,
        )?;
        opts.pod = Some(pod_netns.to_string());
        opts.add_host = add_host.clone();
        iso.apply(&mut opts);
        opts.cgroup_parent = cgroup_parent.clone();
        opts.stop_timeout = pod.termination_grace_period_seconds;
        opts.labels.push(format!("{POD_INIT_LABEL}={pod_name}"));
        out.push(opts);
    }
    Ok(out)
}

/// Canonical (delonix/docker) restart-policy keyword for a manifest value: maps
/// the k8s spellings (`Always`/`OnFailure`/`Never`) to the engine's own
/// (`always`/`on-failure`/`no`); delonix values pass through. The single source
/// of truth for this mapping — used both when lowering a Pod AND when stamping
/// `restartPolicy` for the reconciler, so the DESIRED value matches the OBSERVED
/// one. Without it, `restartPolicy: Always` kept drift red forever against the
/// stored `always` (BUG-0009).
pub fn canonical_restart_policy(value: &str) -> &str {
    match value {
        "Always" => "always",
        "OnFailure" => "on-failure",
        "Never" => "no",
        other => other,
    }
}

/// Refuses a Kubernetes shape this engine cannot honour, naming what to write
/// instead.
///
/// The rule throughout: a field that is parsed and dropped is worse than a field
/// that is refused, because the manifest author believes it took effect. Both
/// shapes below were MEASURED doing exactly that before this function existed.
fn refuse_projected_volume(owner: &str, vol: &PodVolume) -> Result<()> {
    let which = if vol.secret.is_some() {
        "secret"
    } else if vol.config_map.is_some() {
        "configMap"
    } else {
        return Ok(());
    };
    Err(Error::Invalid(format!(
        "Container '{owner}': volume '{}' is a Kubernetes `{which}` volume, which this engine \
         cannot mount at a path of your choosing — measured, it used to fall through to a NAMED \
         VOLUME called '{}', so the container got an empty directory where its credentials \
         should be. Write `envFrom: [{{{}Ref: {{name: ...}}}}]` on the container (every key as an \
         environment variable), and add `{}: true` to the pod spec if you need them as files \
         under {}.",
        vol.name,
        vol.name,
        if which == "secret" {
            "secret"
        } else {
            "configMap"
        },
        if which == "secret" {
            "secretFiles"
        } else {
            "configFiles"
        },
        if which == "secret" {
            "/run/secrets/"
        } else {
            "/run/config/"
        },
    )))
}

/// `envFrom` → the names this engine injects whole (`--secret` / `--config`).
///
/// Returns `(secrets, configs)`. A `prefix` is refused rather than dropped: the
/// variables would arrive under names the author did not ask for, so every read
/// of them in the application would miss.
fn env_from_sources(
    owner: &str,
    env_from: &[PodEnvFromSource],
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut secrets, mut configs) = (Vec::new(), Vec::new());
    for e in env_from {
        if let Some(p) = &e.prefix {
            return Err(Error::Invalid(format!(
                "Container '{owner}': `envFrom[].prefix` ('{p}') is not supported — this engine \
                 injects each key under its own name. Remove the prefix, or rename the keys in \
                 the Secret/Config itself."
            )));
        }
        if let Some(r) = &e.secret_ref {
            secrets.push(r.name.clone());
        }
        for r in [&e.config_map_ref, &e.config_ref].into_iter().flatten() {
            configs.push(r.name.clone());
        }
        if e.secret_ref.is_none() && e.config_map_ref.is_none() && e.config_ref.is_none() {
            return Err(Error::Invalid(format!(
                "Container '{owner}': an `envFrom` entry names neither `secretRef` nor \
                 `configMapRef` — an entry that references nothing injects nothing."
            )));
        }
    }
    Ok((secrets, configs))
}

/// Refuses `env[].valueFrom`, which this engine has no per-key path for.
///
/// Measured before it was parsed at all: `value` is `#[serde(default)]`, so
/// `{name: PW, valueFrom: {secretKeyRef: ...}}` produced `PW=` — the container
/// started, and authenticated with an empty password.
fn refuse_value_from(owner: &str, env: &[PodEnvVar]) -> Result<()> {
    for e in env {
        if let Some(src) = &e.value_from {
            return Err(Error::Invalid(format!(
                "Container '{owner}': env '{}' uses `{}`, and this engine injects a WHOLE Secret \
                 or Config, never one key of it — measured, the variable used to arrive as the \
                 EMPTY STRING. Write `envFrom: [{{secretRef: {{name: ...}}}}]` to bring every key \
                 in, or set the value literally.",
                e.name,
                src.written_as(),
            )));
        }
    }
    Ok(())
}

/// The engine volume that backs an `emptyDir` two or more containers of a pod mount.
///
/// `_` separates: a pod name takes letters, digits, `-` and `.`, so pod `a-b` with
/// `c` can never be pod `a` with `b-c`. A pair too long for a volume name (64), or
/// with a character one does not take, gives its hash instead.
pub fn shared_empty_dir_name(pod: &str, volume: &str) -> String {
    let plain = format!("pod_{pod}_{volume}");
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if plain.len() <= 64 && !plain.contains("..") && plain.chars().all(ok) {
        return plain;
    }
    // FNV-1a: stable across processes, which is all a name needs.
    let hash = plain.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("pod_{hash:016x}")
}

/// Turns every `emptyDir` that MORE THAN ONE container of the pod mounts into a
/// named volume, and returns the names the caller creates (empty) before the first
/// container starts and removes with the pod.
///
/// Sharing files is what an `emptyDir` is for, and each container got a tmpfs of its
/// own: the sidecar read an empty directory and nothing failed (#1762). One mounted
/// by a single container keeps its tmpfs — nobody else can tell the difference.
///
/// `medium: Memory` is refused when shared: there is no memory-backed volume two
/// containers can mount here, and putting on disk what the author kept off it (a key,
/// a token) is not a substitute to make in silence.
pub fn share_empty_dirs(pod: &str, spec: &mut PodSpec) -> Result<Vec<String>> {
    let mut shared = Vec::new();
    for v in &mut spec.volumes {
        let Some(ed) = &v.empty_dir else { continue };
        let users = spec
            .init_containers
            .iter()
            .chain(&spec.containers)
            .filter(|c| c.volume_mounts.iter().any(|m| m.name == v.name))
            .count();
        if users < 2 {
            continue;
        }
        if ed.medium.as_deref() == Some("Memory") {
            return Err(Error::Invalid(format!(
                "pod '{pod}': volume '{}' is an emptyDir with `medium: Memory` mounted by {users} \
                 containers — sharing one in memory is not implemented. Drop `medium` to share it \
                 on the node's disk",
                v.name
            )));
        }
        let name = shared_empty_dir_name(pod, &v.name);
        v.empty_dir = None;
        v.source = Some(name.clone());
        shared.push(name);
    }
    Ok(shared)
}

/// Normalizes ONE Pod container (k8s-shaped) into the flat [`RunOpts`], resolving
/// its `volumeMounts` against the pod-level `volumes`. Shared by the single
/// `kind: Container` and each member of a `kind: Pod`.
///
/// `secret_files`/`config_files` are the POD's, not the container's: they decide
/// how every `envFrom` of every member arrives (env or file), and a pod whose
/// members disagreed about that would be two different runtime shapes under one
/// netns.
#[allow(clippy::too_many_arguments)]
pub fn container_to_run_opts(
    name: &str,
    namespace: Option<String>,
    c: PodContainer,
    pod_volumes: &[PodVolume],
    network: String,
    restart_policy: &str,
    hostname: Option<String>,
    expose: Option<u16>,
    detach: bool,
    secret_files: bool,
    config_files: bool,
    notices: &mut Vec<Notice>,
) -> Result<RunOpts> {
    // `command` (k8s) IS the entrypoint override and `args` (k8s) ARE its
    // arguments — the same split this engine's own two fields make, so each maps
    // straight across. This used to peel `command[0]` off as the entrypoint and
    // push the remainder in front of `args`, because the entrypoint could hold
    // only one element; it composed to the same argv, but by reassembling what
    // the manifest had already separated.
    let (entrypoint, command) = if c.command.is_empty() {
        (None, c.args)
    } else {
        (Some(c.command), c.args)
    };

    // ports: publish only those declaring a hostPort (a bare containerPort is
    // informational in k8s and does not publish).
    let mut ports = Vec::new();
    for p in &c.ports {
        if let Some(hp) = p.host_port {
            let proto = p.protocol.as_deref().unwrap_or("tcp").to_lowercase();
            let base = format!("{hp}:{}/{}", p.container_port, proto);
            ports.push(match &p.host_ip {
                Some(ip) => format!("{ip}:{base}"),
                None => base,
            });
        }
    }

    refuse_value_from(name, &c.env)?;
    let env: Vec<String> = c
        .env
        .iter()
        .map(|e| format!("{}={}", e.name, e.value))
        .collect();
    let (secret, config) = env_from_sources(name, &c.env_from)?;

    // volumeMounts resolved against the pod volumes; emptyDir → tmpfs (ephemeral).
    let vmap: std::collections::HashMap<&str, &PodVolume> =
        pod_volumes.iter().map(|v| (v.name.as_str(), v)).collect();
    let mut volumes = Vec::new();
    let mut tmpfs = Vec::new();
    for m in &c.volume_mounts {
        let ro = if m.read_only { ":ro" } else { "" };
        let vol = vmap.get(m.name.as_str()).ok_or_else(|| {
            Error::Invalid(format!(
                "Container '{name}': volumeMount '{}' has no matching entry in spec.volumes",
                m.name
            ))
        })?;
        refuse_projected_volume(name, vol)?;
        if let Some(hp) = &vol.host_path {
            volumes.push(format!("{}:{}{ro}", hp.path, m.mount_path));
        } else if let Some(pvc) = &vol.pvc {
            volumes.push(format!("{}:{}{ro}", pvc.claim_name, m.mount_path));
        } else if let Some(src) = &vol.source {
            volumes.push(format!("{}:{}{ro}", src, m.mount_path));
        } else if let Some(ed) = &vol.empty_dir {
            // Mounted by this container alone (`share_empty_dirs` already turned a
            // shared one into a volume): a tmpfs of its own. In Kubernetes a
            // `medium` that is absent or `""` means node DISK, so a manifest that
            // uses it as build or upload scratch starts consuming HOST RAM. Said,
            // because the author cannot see it.
            match ed.medium.as_deref() {
                Some("Memory") => {}
                Some("") | None => notices.push(Notice::new(
                    "warning: volume '{vol}': emptyDir without `medium: Memory` is \
                     node DISK in Kubernetes, but this engine backs one mounted by a \
                     single container with tmpfs (host RAM, no `size=` — up to half the RAM). Declare \
                     `medium: Memory` to say so explicitly, or use a named volume \
                     for large scratch space.",
                    &[("vol", &vol.name)],
                )),
                Some(outro) => notices.push(Notice::new(
                    "warning: volume '{vol}': unknown emptyDir medium '{medium}' \
                     (Kubernetes defines \"\" and \"Memory\"); treated as tmpfs.",
                    &[("vol", &vol.name), ("medium", outro)],
                )),
            }
            tmpfs.push(m.mount_path.clone());
        } else {
            volumes.push(format!("{}:{}{ro}", vol.name, m.mount_path));
        }
    }

    // resources.limits → memory/cpus (requests are advisory, ignored), plus the
    // cgroup2 knobs that have no k8s field and keep the names the grouped form
    // of `kind: Container` already gives them.
    let (mut memory, mut cpus) = (None, None);
    let (mut cpu_weight, mut cpuset, mut io_weight) = (None, None, None);
    if let Some(res) = &c.resources {
        if let Some(lim) = &res.limits {
            refuse_unknown_resources(name, "limits", lim)?;
            memory = lim.memory.clone();
            cpus = lim.cpu.as_deref().map(cpu_quantity_to_cores);
        }
        // `requests` are advisory here, but a resource name under them is still
        // refused: an author who asks for a GPU under `requests` — which is
        // where a Kubernetes example often puts it — has to be told, or the
        // silence is the same silence, one key over.
        if let Some(req) = &res.requests {
            refuse_unknown_resources(name, "requests", req)?;
        }
        cpu_weight = res.cpu_weight.clone();
        cpuset = res.cpuset.clone();
        io_weight = res.io_weight.clone();
    }

    // securityContext → privileged/user/read_only/cap_add/cap_drop.
    let (mut privileged, mut user, mut read_only, mut cap_add, mut cap_drop) =
        (false, None, false, Vec::new(), Vec::new());
    let (mut apparmor, mut selinux) = (None, None);
    let mut derived_sec_opt: Vec<String> = Vec::new();
    if let Some(sc) = &c.security_context {
        privileged = sc.privileged;
        read_only = sc.read_only_root_filesystem;
        user = match (sc.run_as_user, sc.run_as_group) {
            (Some(u), Some(g)) => Some(format!("{u}:{g}")),
            (Some(u), None) => Some(u.to_string()),
            (None, Some(_)) => {
                return Err(Error::Invalid(format!(
                    "container '{name}': securityContext.runAsGroup needs a runAsUser — \
                     this engine sets the group as part of the user (`uid:gid`), so a \
                     group alone would fall back to the image's user and read as applied"
                )))
            }
            (None, None) => None,
        };
        if let Some(caps) = &sc.capabilities {
            cap_add = caps.add.clone();
            cap_drop = caps.drop.clone();
        }
        if let Some(p) = &sc.app_armor_profile {
            apparmor = p.to_engine(name)?;
        }
        if let Some(o) = &sc.se_linux_options {
            selinux = Some(o.to_context(name)?);
        }
        if let Some(v) = sc.allow_privilege_escalation {
            // INVERTED, and the only mapping here that is: k8s says «may this
            // process gain privileges», the engine's flag says «no new
            // privileges». Writing them the same way round would turn the
            // commonest hardening line in Kubernetes into its opposite.
            derived_sec_opt.push(format!("no-new-privileges={}", !v));
        }
        if let Some(prof) = &sc.seccomp_profile {
            if let Some(o) = prof.to_engine(name)? {
                derived_sec_opt.push(o);
            }
        }
    }
    // Refused, not dropped. The message names the declarative replacement,
    // because a refusal with no way forward only moves the problem.
    if c.env_file.is_some() {
        return Err(Error::Invalid(format!(
            "container '{name}': envFile is refused here — `--env-file` reads a path on \
             THIS node's filesystem when the container is created, so the same manifest \
             applies on a node that has the file and fails on one that does not, with no Kind \
             declaring the dependency. Put the variables in a `kind: Secret` or a \
             `kind: Config` and name it in `envFrom`"
        )));
    }
    let security_opt = merge_security_opts(name, &c.security_opt, derived_sec_opt)?;
    let health = c
        .readiness_probe
        .as_ref()
        .map(|p| probe_to_health(name, p))
        .transpose()?;

    // restartPolicy: k8s → delonix (delonix values pass through).
    let restart = canonical_restart_policy(restart_policy).to_string();

    Ok(RunOpts {
        detach,
        name: Some(name.to_string()),
        hostname,
        user,
        net: network,
        namespace,
        expose,
        volumes,
        ports,
        privileged,
        entrypoint,
        restart,
        env,
        image: c.image,
        command,
        memory,
        cpus,
        read_only,
        cap_add,
        cap_drop,
        apparmor,
        selinux,
        security_opt,
        ulimit: c.ulimit.clone(),
        log_driver: c.log_driver.clone(),
        tmpfs,
        workdir: c.working_dir,
        secret,
        secret_files,
        config,
        config_files,
        cpu_weight,
        cpuset,
        io_weight,
        devices: c.devices,
        gpus: c.gpus,
        health,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::canonical_restart_policy;

    /// BUG-0009: the reconciler stamps the DESIRED policy through this mapping
    /// so it matches the OBSERVED (engine-canonical) value. The k8s spellings
    /// must fold to the delonix ones, and delonix values must pass through —
    /// otherwise `restartPolicy` diffs forever against the stored value.
    #[test]
    fn restart_policy_maps_k8s_to_canonical_and_passes_delonix_through() {
        assert_eq!(canonical_restart_policy("Always"), "always");
        assert_eq!(canonical_restart_policy("OnFailure"), "on-failure");
        assert_eq!(canonical_restart_policy("Never"), "no");
        // delonix/docker spellings are already canonical.
        for p in [
            "always",
            "on-failure",
            "unless-stopped",
            "no",
            "on-failure:3",
        ] {
            assert_eq!(canonical_restart_policy(p), p, "{p} should pass through");
        }
    }
}

/// ADR-0127: a member's `readinessProbe` is its healthcheck.
#[cfg(test)]
mod probe_tests {
    use super::*;

    fn spec(probe: &str) -> PodSpec {
        serde_json::from_str(&format!(
            r#"{{"containers":[{{"name":"c","image":"nginx","readinessProbe":{probe}}}]}}"#
        ))
        .unwrap()
    }

    fn health(probe: &str) -> crate::HealthConfig {
        let mut notices = Vec::new();
        match pod_to_run_opts("web", None, spec(probe), &mut notices) {
            Ok(o) => o.health.expect("the probe must become the healthcheck"),
            Err(e) => panic!("should be accepted, was refused: {e}"),
        }
    }

    fn refused(probe: &str) -> String {
        let mut notices = Vec::new();
        match pod_to_run_opts("web", None, spec(probe), &mut notices) {
            Ok(_) => panic!("{probe} should be refused, was accepted"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_shell_command_is_the_shell_form_and_kubernetes_defaults_apply() {
        let h = health(r#"{"exec":{"command":["/bin/sh","-c","pg_isready -U app"]}}"#);
        assert_eq!(h.cmd, "pg_isready -U app");
        assert!(h.exec.is_empty() && h.net.is_none());
        assert_eq!(
            (
                h.interval_secs,
                h.timeout_secs,
                h.retries,
                h.start_period_secs
            ),
            (10, 1, 3, 0),
            "Kubernetes' defaults, not Docker's"
        );
    }

    #[test]
    fn any_other_command_runs_without_a_shell_and_the_timing_is_read() {
        let h = health(
            r#"{"exec":{"command":["/app/health","--live"]},"periodSeconds":5,"timeoutSeconds":2,"failureThreshold":7,"initialDelaySeconds":30}"#,
        );
        assert_eq!(h.exec, vec!["/app/health", "--live"]);
        assert!(h.cmd.is_empty());
        assert_eq!(
            (
                h.interval_secs,
                h.timeout_secs,
                h.retries,
                h.start_period_secs
            ),
            (5, 2, 7, 30)
        );
        // `sh -c` from a PATH lookup is not `/bin/sh`: kept as the argv written.
        let h = health(r#"{"exec":{"command":["sh","-c","true"]}}"#);
        assert_eq!(h.exec, vec!["sh", "-c", "true"]);
    }

    #[test]
    fn http_and_tcp_become_the_engines_network_probe() {
        let h = health(r#"{"httpGet":{"path":"/healthz","port":8080}}"#);
        let net = h.net.expect("httpGet is a network probe");
        assert_eq!(
            (net.port, net.http_path.as_deref()),
            (8080, Some("/healthz"))
        );
        let h = health(r#"{"httpGet":{"port":80,"scheme":"HTTP"}}"#);
        assert_eq!(h.net.unwrap().http_path.as_deref(), Some("/"));
        let h = health(r#"{"tcpSocket":{"port":5432}}"#);
        let net = h.net.unwrap();
        assert_eq!((net.port, net.http_path), (5432, None));
    }

    #[test]
    fn what_the_engine_cannot_run_is_refused_by_name() {
        for (probe, word) in [
            (r#"{"grpc":{"port":9000}}"#, "grpc"),
            (r#"{"httpGet":{"port":443,"scheme":"HTTPS"}}"#, "scheme"),
            (r#"{"httpGet":{"port":80,"host":"10.0.0.1"}}"#, "host"),
            (
                r#"{"httpGet":{"port":80,"httpHeaders":[{"name":"a","value":"b"}]}}"#,
                "httpHeaders",
            ),
            (r#"{"httpGet":{"port":"http"}}"#, "port number"),
            (r#"{"tcpSocket":{"port":0}}"#, "port number"),
            (
                r#"{"tcpSocket":{"port":80},"successThreshold":2}"#,
                "successThreshold",
            ),
            (
                r#"{"tcpSocket":{"port":80},"terminationGracePeriodSeconds":5}"#,
                "terminationGracePeriodSeconds",
            ),
            (
                r#"{"tcpSocket":{"port":80},"periodSeconds":0}"#,
                "periodSeconds",
            ),
            (r#"{"exec":{"command":[]}}"#, "empty"),
            (r#"{}"#, "exactly one"),
            (
                r#"{"exec":{"command":["true"]},"tcpSocket":{"port":80}}"#,
                "exactly one",
            ),
        ] {
            let e = refused(probe);
            assert!(e.contains(word), "{probe}: «{e}» does not name {word}");
        }
    }

    #[test]
    fn an_unknown_key_inside_the_probe_is_a_parse_error() {
        let r: std::result::Result<PodSpec, _> = serde_json::from_str(
            r#"{"containers":[{"image":"nginx","readinessProbe":{"tcpSocket":{"port":80},"periodSecond":5}}]}"#,
        );
        assert!(r.unwrap_err().to_string().contains("periodSecond"));
    }

    #[test]
    fn an_init_container_with_a_probe_is_refused() {
        let pod: PodSpec = serde_json::from_str(
            r#"{"containers":[{"image":"nginx"}],"initContainers":[{"name":"m","image":"alpine","readinessProbe":{"tcpSocket":{"port":80}}}]}"#,
        )
        .unwrap();
        let inits: Vec<PodContainer> = serde_json::from_str(
            r#"[{"name":"m","image":"alpine","readinessProbe":{"tcpSocket":{"port":80}}}]"#,
        )
        .unwrap();
        let mut notices = Vec::new();
        match pod_init_run_opts("web", None, inits, &pod, "netns", &mut notices) {
            Ok(_) => panic!("an init container's probe must be refused"),
            Err(e) => assert!(e.to_string().contains("initContainers[0]"), "{e}"),
        }
    }

    #[test]
    fn a_member_without_a_probe_has_no_healthcheck() {
        let pod: PodSpec =
            serde_json::from_str(r#"{"containers":[{"name":"c","image":"nginx"}]}"#).unwrap();
        let mut notices = Vec::new();
        let o = pod_to_run_opts("web", None, pod, &mut notices).unwrap_or_else(|e| panic!("{e}"));
        assert!(o.health.is_none());
    }
}

#[cfg(test)]
mod mac_profile_tests {
    use super::*;

    fn run(json: &str) -> Result<RunOpts> {
        let spec: PodSpec = serde_json::from_str(json).unwrap();
        let mut notices = Vec::new();
        pod_to_run_opts("web", None, spec, &mut notices)
    }

    // `RunOpts` has no `Debug`: `unwrap`/`expect` would print the Ok side.
    fn ok(json: &str) -> RunOpts {
        match run(json) {
            Ok(o) => o,
            Err(e) => panic!("should be accepted, was refused: {e}"),
        }
    }

    fn err(json: &str) -> String {
        match run(json) {
            Ok(_) => panic!("should be refused, was accepted"),
            Err(e) => e.to_string(),
        }
    }

    /// Wraps a container-level `securityContext` body into a whole spec.
    fn with(sc: &str) -> String {
        format!(r#"{{"containers":[{{"name":"c","image":"nginx","securityContext":{sc}}}]}}"#)
    }

    /// **The gap this module closes.** `kind: Container` takes `apparmor` and
    /// `selinux`; `RunOpts` has carried both all along. A `kind: Application`
    /// had no way to ask for either, so the Kind the catalog points workloads
    /// at could not be MAC-confined at all — while the Kind it is announced as
    /// replacing could.
    #[test]
    fn a_localhost_profile_reaches_the_engine_by_name() {
        let o = ok(&with(
            r#"{"appArmorProfile":{"type":"Localhost","localhostProfile":"delonix-default"}}"#,
        ));
        assert_eq!(o.apparmor.as_deref(), Some("delonix-default"));
    }

    /// k8s' `Unconfined` and the engine's `unconfined` are the same statement,
    /// and the engine's `effectively_unconfined` keys on that exact word.
    #[test]
    fn unconfined_maps_to_the_word_the_engine_keys_on() {
        let o = ok(&with(r#"{"appArmorProfile":{"type":"Unconfined"}}"#));
        assert_eq!(o.apparmor.as_deref(), Some("unconfined"));
    }

    /// `RuntimeDefault` IS what omitting already means here, so it is accepted
    /// and changes nothing — a spec written for Kubernetes loads unchanged
    /// instead of being refused over a word that agrees with us.
    #[test]
    fn runtime_default_is_accepted_and_changes_nothing() {
        let o = ok(&with(r#"{"appArmorProfile":{"type":"RuntimeDefault"}}"#));
        assert_eq!(o.apparmor, None);
        let bare = ok(r#"{"containers":[{"name":"c","image":"nginx"}]}"#);
        assert_eq!(bare.apparmor, None, "and it says the same as omitting it");
    }

    /// A `Localhost` that names no profile would confine nothing while reading
    /// as if it confined something.
    #[test]
    fn localhost_without_a_profile_is_refused() {
        for sc in [
            r#"{"appArmorProfile":{"type":"Localhost"}}"#,
            r#"{"appArmorProfile":{"type":"Localhost","localhostProfile":"  "}}"#,
        ] {
            let e = err(&with(sc));
            assert!(e.contains("localhostProfile"), "{e}");
        }
    }

    /// A profile named next to a `type` that never applies it is refused, not
    /// dropped — which is also what Kubernetes itself does.
    #[test]
    fn a_profile_named_under_the_wrong_type_is_refused() {
        let e = err(&with(
            r#"{"appArmorProfile":{"type":"Unconfined","localhostProfile":"delonix-default"}}"#,
        ));
        assert!(e.contains("belongs only to `type: Localhost`"), "{e}");
    }

    /// A typo'd type must not be taken for a profile name: `Localhsot` would
    /// confine nothing.
    #[test]
    fn an_unknown_type_is_refused_and_the_three_are_named() {
        let e = err(&with(r#"{"appArmorProfile":{"type":"Localhsot"}}"#));
        assert!(e.contains("Localhsot"), "it must quote the typo back: {e}");
        for known in ["Unconfined", "RuntimeDefault", "Localhost"] {
            assert!(e.contains(known), "{known} must be named: {e}");
        }
    }

    /// The four parts compose the context the engine writes to `setexeccon`,
    /// in SELinux' own order.
    #[test]
    fn the_four_selinux_parts_compose_the_context() {
        let o = ok(&with(
            r#"{"seLinuxOptions":{"user":"system_u","role":"system_r",
                "type":"container_t","level":"s0:c1,c2"}}"#,
        ));
        assert_eq!(
            o.selinux.as_deref(),
            Some("system_u:system_r:container_t:s0:c1,c2")
        );
    }

    /// **The refusal that costs the most to get wrong.** Kubernetes lets a spec
    /// give only `level` and leaves the rest to the runtime's defaults. This
    /// engine has none: it writes what it is given to
    /// `/proc/thread-self/attr/exec`. Composing `::container_t:` would fail
    /// with EINVAL at container start, far from the file — and falling back to
    /// the engine's own context instead would silently lose the MCS separation
    /// between containers, which `apply_selinux`'s own doc refuses to do.
    #[test]
    fn a_partial_selinux_context_is_refused_and_says_which_parts_are_missing() {
        let e = err(&with(r#"{"seLinuxOptions":{"level":"s0:c1,c2"}}"#));
        for part in ["user", "role", "type"] {
            assert!(e.contains(part), "{part} must be named as missing: {e}");
        }
        assert!(
            e.contains("MCS"),
            "the refusal must say what is lost, not just that it refuses: {e}"
        );
    }

    /// An empty string is not a part: it would compose a context the kernel
    /// rejects.
    #[test]
    fn a_blank_selinux_part_counts_as_missing() {
        let e = err(&with(
            r#"{"seLinuxOptions":{"user":"system_u","role":"","type":"container_t","level":"s0"}}"#,
        ));
        assert!(e.contains("role"), "{e}");
    }

    /// Pod level has no destination, and the refusal now points at the place
    /// that does — it used to say «not yet anywhere», which stopped being true
    /// the moment the container gained the field.
    #[test]
    fn at_pod_level_both_are_refused_and_point_at_the_container() {
        for key in ["appArmorProfile", "seLinuxOptions"] {
            let e = err(&format!(
                r#"{{"securityContext":{{"{key}":{{"type":"RuntimeDefault"}}}},
                   "containers":[{{"name":"c","image":"nginx"}}]}}"#
            ));
            assert!(e.contains(key), "{e}");
            assert!(
                e.contains("container's own `securityContext`"),
                "the refusal must name where it DOES work: {e}"
            );
        }
    }
}

#[cfg(test)]
mod isolation_tests {
    use super::*;

    fn run(json: &str) -> Result<RunOpts> {
        let spec: PodSpec = serde_json::from_str(json).unwrap();
        let mut notices = Vec::new();
        pod_to_run_opts("web", None, spec, &mut notices)
    }

    // `RunOpts` has no `Debug`, so `unwrap`/`expect` are unavailable on
    // `Result<RunOpts>`: both would print the Ok side on failure.
    fn ok(json: &str) -> RunOpts {
        match run(json) {
            Ok(o) => o,
            Err(e) => panic!("should be accepted, was refused: {e}"),
        }
    }

    fn err(json: &str) -> String {
        match run(json) {
            Ok(_) => panic!("should be refused, was accepted"),
            Err(e) => e.to_string(),
        }
    }

    const ONE: &str = r#""containers":[{"name":"c","image":"nginx"}]"#;

    /// **The gap this module closes.** `kind: Container` takes `hostPid`,
    /// `hostIpc`, `userns` and `sysctl`; `RunOpts` has carried all four for a
    /// long time. What was missing was only the Pod-shaped SURFACE, so the Kind
    /// the catalog points workloads at could not ask for any of them.
    #[test]
    fn the_three_namespace_switches_reach_run_opts() {
        let o = ok(&format!(r#"{{"hostPID":true,"hostIPC":true,{ONE}}}"#));
        assert!(o.host_pid);
        assert!(o.host_ipc);
    }

    /// Nothing written means nothing claimed: an omitted switch must not be
    /// turned into an explicit `false`, because the engine's own default is not
    /// the same statement (in rootless it always gets a user namespace).
    #[test]
    fn omitting_them_claims_nothing() {
        let o = ok(&format!(r#"{{{ONE}}}"#));
        assert!(!o.host_pid);
        assert!(!o.host_ipc);
        assert!(!o.userns, "an omitted hostUsers must not request a userns");
        assert!(
            !o.no_userns,
            "an omitted hostUsers must not forbid one either"
        );
    }

    /// `hostUsers` is INVERTED against the engine's flag, and this is the test
    /// that pins the inversion. `hostUsers: false` (k8s: do not share the
    /// host's user namespace) is `userns: true` here. Getting this backwards
    /// would hand a container the host's root instead of a mapped one, with
    /// nothing in the output to show it.
    #[test]
    fn host_users_false_asks_for_a_user_namespace_of_its_own() {
        let o = ok(&format!(r#"{{"hostUsers":false,{ONE}}}"#));
        assert!(o.userns, "hostUsers: false means: give me my own userns");
        assert!(!o.no_userns);
    }

    /// And the other way: sharing the host's user namespace is the engine's
    /// `no_userns`, which in rootless it REFUSES with its own measured message
    /// rather than pretending. Mapping the value is what makes that refusal
    /// reachable from a manifest at all.
    #[test]
    fn host_users_true_asks_to_share_the_hosts() {
        let o = ok(&format!(r#"{{"hostUsers":true,{ONE}}}"#));
        assert!(o.no_userns, "hostUsers: true means: share the host's");
        assert!(!o.userns);
    }

    /// k8s writes a sysctl as `{name, value}`; the engine takes `name=value`.
    #[test]
    fn sysctls_are_translated_to_the_engines_spelling() {
        let o = ok(&format!(
            r#"{{"securityContext":{{"sysctls":[
                {{"name":"net.core.somaxconn","value":"1024"}},
                {{"name":"net.ipv4.ip_unprivileged_port_start","value":"80"}}]}},{ONE}}}"#
        ));
        assert_eq!(
            o.sysctl,
            [
                "net.core.somaxconn=1024",
                "net.ipv4.ip_unprivileged_port_start=80"
            ]
        );
    }

    /// An entry naming nothing is refused rather than passed on as `=1024`,
    /// which the engine would reject far from the file that wrote it.
    #[test]
    fn a_sysctl_without_a_name_is_refused() {
        let e = err(&format!(
            r#"{{"securityContext":{{"sysctls":[{{"name":"","value":"1024"}}]}},{ONE}}}"#
        ));
        assert!(e.contains("empty `name`"), "{e}");
    }

    /// **The silent drop this closes.** `PodSpec` is not
    /// `deny_unknown_fields` and the manifest validator looks only at `spec`
    /// and `spec.containers[]`, so a pod-level `securityContext.runAsUser`
    /// was swallowed by serde: a spec that asked not to be root ran as root
    /// with nothing printed anywhere. Every refused key names itself and says
    /// what to write instead.
    #[test]
    fn each_refused_pod_level_security_key_names_itself() {
        for (key, written) in [
            ("runAsUser", "1000"),
            ("runAsGroup", "1000"),
            ("runAsNonRoot", "true"),
            ("fsGroup", "2000"),
            ("fsGroupChangePolicy", r#""OnRootMismatch""#),
            ("supplementalGroups", "[3000]"),
            ("seLinuxOptions", r#"{"level":"s0:c1,c2"}"#),
            ("seccompProfile", r#"{"type":"RuntimeDefault"}"#),
            ("appArmorProfile", r#"{"type":"RuntimeDefault"}"#),
            ("windowsOptions", r#"{"hostProcess":false}"#),
        ] {
            let e = err(&format!(
                r#"{{"securityContext":{{"{key}":{written}}},{ONE}}}"#
            ));
            assert!(
                e.contains(key),
                "the refusal must quote back the key the author wrote; got: {e}"
            );
            assert!(
                e.contains("refused rather than ignored"),
                "the refusal must say it is a refusal, not a silent drop; got: {e}"
            );
        }
    }

    /// The refusal fires ONCE for the pod, not once per container: the same
    /// spec would otherwise produce the same sentence as many times as it has
    /// members, which reads as several problems instead of one.
    #[test]
    fn a_refusal_is_reported_once_for_a_multi_member_pod() {
        let spec: PodSpec = serde_json::from_str(
            r#"{"securityContext":{"fsGroup":2000},"containers":[
                {"name":"a","image":"nginx"},{"name":"b","image":"redis"}]}"#,
        )
        .unwrap();
        let mut notices = Vec::new();
        match pod_member_run_opts("web", None, spec, "web-netns", &mut notices) {
            Ok(_) => panic!("should be refused, was accepted"),
            Err(e) => {
                let t = e.to_string();
                assert_eq!(t.matches("fsGroup").count(), 1, "{t}");
            }
        }
    }

    /// The two shapes must not diverge, which is the bug `hostAliases` was
    /// wired to close: a single-container Application and a multi-member Pod
    /// read the same pod-level facts through the same function.
    #[test]
    fn a_multi_member_pod_carries_the_facts_on_every_member() {
        let spec: PodSpec = serde_json::from_str(
            r#"{"hostPID":true,"hostUsers":false,
                "securityContext":{"sysctls":[{"name":"net.core.somaxconn","value":"1024"}]},
                "containers":[{"name":"a","image":"nginx"},{"name":"b","image":"redis"}]}"#,
        )
        .unwrap();
        let mut notices = Vec::new();
        let all = match pod_member_run_opts("web", None, spec, "web-netns", &mut notices) {
            Ok(v) => v,
            Err(e) => panic!("should be accepted, was refused: {e}"),
        };
        assert_eq!(all.len(), 2);
        for o in &all {
            assert!(o.host_pid);
            assert!(o.userns);
            assert_eq!(o.sysctl, ["net.core.somaxconn=1024"]);
        }
    }
}

#[cfg(test)]
mod secrets_and_configs_tests {
    use super::*;

    fn run(json: &str) -> Result<RunOpts> {
        let spec: PodSpec = serde_json::from_str(json).unwrap();
        let mut notices = Vec::new();
        pod_to_run_opts("web", None, spec, &mut notices)
    }

    // `RunOpts` does not implement `Debug`, so neither `expect` nor `unwrap` is
    // available on a `Result<RunOpts>`: both print the Ok side on failure.
    fn ok(json: &str) -> RunOpts {
        match run(json) {
            Ok(o) => o,
            Err(e) => panic!("should be accepted, was refused: {e}"),
        }
    }

    fn err(json: &str) -> String {
        match run(json) {
            Ok(_) => panic!("should be refused, was accepted"),
            Err(e) => e.to_string(),
        }
    }

    /// **The gap this module closes.** A `kind: Application` lowers to a `Pod`,
    /// and a Pod had no field that named a `kind: Secret` or a `kind: Config` —
    /// `env` carried literal `name`/`value` pairs and nothing else. So the Kind
    /// the catalog points every container service at (ADR-0086 D4) could not
    /// consume either of the two Kinds that exist to feed it, while the
    /// `kind: Container` it is announced as replacing could.
    #[test]
    fn env_from_brings_a_whole_secret_and_a_whole_config_in() {
        let o = ok(r#"{"containers":[{"name":"c","image":"nginx","envFrom":[
            {"secretRef":{"name":"db-credentials"}},
            {"configMapRef":{"name":"app-settings"}}]}]}"#);
        assert_eq!(o.secret, ["db-credentials"]);
        assert_eq!(o.config, ["app-settings"]);
        // Env mode is the default: the keys arrive as variables, not as files.
        assert!(!o.secret_files);
        assert!(!o.config_files);
    }

    /// `configRef` is accepted beside Kubernetes' `configMapRef` because the Kind
    /// here is called `Config`, and a writer who never touched Kubernetes should
    /// not have to write "ConfigMap" to reach it.
    #[test]
    fn the_delonix_spelling_config_ref_reaches_the_same_place() {
        let o = ok(
            r#"{"containers":[{"name":"c","image":"nginx","envFrom":[{"configRef":{"name":"app-settings"}}]}]}"#,
        );
        assert_eq!(o.config, ["app-settings"]);
    }

    /// The pod decides how they arrive, and it reaches every member.
    #[test]
    fn secret_files_and_config_files_switch_them_to_files() {
        let o = ok(
            r#"{"secretFiles":true,"configFiles":true,"containers":[{"name":"c",
            "image":"nginx","envFrom":[{"secretRef":{"name":"s"}},{"configRef":{"name":"c"}}]}]}"#,
        );
        assert!(o.secret_files, "secrets should arrive under /run/secrets/");
        assert!(o.config_files, "configs should arrive under /run/config/");
    }

    /// **Regression, measured.** `PodEnvVar::value` is `#[serde(default)]`, so a
    /// `valueFrom` block parsed into nothing and the variable was built as
    /// `PW=` — an empty string where a password belonged. The container started
    /// and authenticated as nobody. It is a REFUSAL now, and the message names
    /// `envFrom`, which is the shape that works.
    #[test]
    fn value_from_is_refused_instead_of_becoming_an_empty_string() {
        let e = err(r#"{"containers":[{"name":"c","image":"nginx","env":[
            {"name":"PW","valueFrom":{"secretKeyRef":{"name":"db","key":"password"}}}]}]}"#);
        assert!(e.contains("valueFrom.secretKeyRef"), "{e}");
        assert!(e.contains("EMPTY STRING"), "{e}");
        assert!(e.contains("envFrom"), "names the shape that works: {e}");
    }

    /// Every arm of `valueFrom` is named back to the author, not just the one
    /// that prompted the refusal.
    #[test]
    fn each_value_from_arm_is_named_in_its_own_refusal() {
        for (field, want) in [
            ("configMapKeyRef", "valueFrom.configMapKeyRef"),
            ("fieldRef", "valueFrom.fieldRef"),
            ("resourceFieldRef", "valueFrom.resourceFieldRef"),
        ] {
            let e = err(&format!(
                r#"{{"containers":[{{"name":"c","image":"nginx","env":[{{"name":"X","valueFrom":{{"{field}":{{"name":"a","key":"b"}}}}}}]}}]}}"#
            ));
            assert!(e.contains(want), "{field}: {e}");
        }
        // A `valueFrom` that names nothing sets nothing either, so it is refused
        // too rather than passing as a literal empty value.
        let e = err(
            r#"{"containers":[{"name":"c","image":"nginx","env":[{"name":"X","valueFrom":{}}]}]}"#,
        );
        assert!(e.contains("valueFrom"), "{e}");
    }

    #[test]
    fn an_empty_dir_two_containers_mount_becomes_one_volume() {
        let mut spec: PodSpec = serde_json::from_str(
            r#"{"initContainers":[{"name":"i","image":"a","volumeMounts":[{"name":"w","mountPath":"/o"}]}],
            "containers":[
            {"name":"a","image":"a","volumeMounts":[{"name":"w","mountPath":"/w"},{"name":"own","mountPath":"/t"}]},
            {"name":"b","image":"a","volumeMounts":[{"name":"w","mountPath":"/w"}]}],
            "volumes":[{"name":"w","emptyDir":{}},{"name":"own","emptyDir":{}}]}"#,
        )
        .unwrap();
        assert_eq!(share_empty_dirs("p", &mut spec).unwrap(), ["pod_p_w"]);
        assert_eq!(spec.volumes[0].source.as_deref(), Some("pod_p_w"));
        assert!(spec.volumes[0].empty_dir.is_none());
        assert!(spec.volumes[1].empty_dir.is_some(), "one user keeps tmpfs");
    }

    #[test]
    fn a_shared_empty_dir_in_memory_is_refused_rather_than_put_on_disk() {
        let mut spec: PodSpec = serde_json::from_str(
            r#"{"containers":[
            {"name":"a","image":"a","volumeMounts":[{"name":"k","mountPath":"/k"}]},
            {"name":"b","image":"a","volumeMounts":[{"name":"k","mountPath":"/k"}]}],
            "volumes":[{"name":"k","emptyDir":{"medium":"Memory"}}]}"#,
        )
        .unwrap();
        let e = share_empty_dirs("p", &mut spec).unwrap_err().to_string();
        assert!(e.contains("medium: Memory"), "{e}");
    }

    #[test]
    fn shared_empty_dir_names_do_not_collide_and_fit() {
        assert_ne!(
            shared_empty_dir_name("a-b", "c"),
            shared_empty_dir_name("a", "b-c")
        );
        let long = shared_empty_dir_name(&"p".repeat(63), "data");
        assert!(long.len() <= 64, "{long}");
        assert_ne!(long, shared_empty_dir_name(&"p".repeat(63), "logs"));
    }

    /// **Regression, measured.** A Kubernetes `volumes[].secret` fell through
    /// every arm of `PodVolume` and landed on the final `else`, which treats the
    /// entry as a NAMED VOLUME: `{"name":"creds","secret":{...}}` mounted at
    /// `/etc/creds` produced the mount `creds:/etc/creds`. The container got an
    /// empty directory where its credentials should be — and `delonix kube play`
    /// is advertised as running a plain k8s Pod as-is, so this was reachable
    /// with an unmodified upstream manifest.
    #[test]
    fn a_kubernetes_secret_volume_is_refused_not_turned_into_a_named_volume() {
        let e = err(
            r#"{"containers":[{"name":"c","image":"nginx","volumeMounts":[
            {"name":"creds","mountPath":"/etc/creds"}]}],
            "volumes":[{"name":"creds","secret":{"secretName":"db-credentials"}}]}"#,
        );
        assert!(e.contains("NAMED VOLUME"), "says what it used to do: {e}");
        assert!(e.contains("envFrom"), "says what to write instead: {e}");
        assert!(e.contains("secretFiles"), "and how to get files: {e}");
    }

    #[test]
    fn a_kubernetes_configmap_volume_is_refused_the_same_way() {
        let e = err(
            r#"{"containers":[{"name":"c","image":"nginx","volumeMounts":[
            {"name":"cfg","mountPath":"/etc/cfg"}]}],
            "volumes":[{"name":"cfg","configMap":{"name":"app-settings"}}]}"#,
        );
        assert!(e.contains("configMap"), "{e}");
        assert!(e.contains("configFiles"), "{e}");
    }

    /// A prefix would rename every imported variable, so every read of them in
    /// the application would miss. Refused, not dropped.
    #[test]
    fn an_env_from_prefix_is_refused() {
        let e = err(
            r#"{"containers":[{"name":"c","image":"nginx","envFrom":[{"secretRef":{"name":"s"},"prefix":"APP_"}]}]}"#,
        );
        assert!(e.contains("prefix"), "{e}");
        assert!(e.contains("APP_"), "quotes it back: {e}");
    }

    /// An entry that references nothing injects nothing — a typo in the key name
    /// (`secretRefs`, `secret`) lands here, and silence would read as success.
    #[test]
    fn an_env_from_entry_that_names_nothing_is_refused() {
        let e = err(r#"{"containers":[{"name":"c","image":"nginx","envFrom":[{}]}]}"#);
        assert!(e.contains("neither"), "{e}");
    }

    /// A Pod with no `envFrom` must behave exactly as before — the whole slice is
    /// additive, and this is the assertion that says so.
    #[test]
    fn a_pod_without_env_from_is_untouched() {
        let o =
            ok(r#"{"containers":[{"name":"c","image":"nginx","env":[{"name":"A","value":"1"}]}]}"#);
        assert_eq!(o.env, ["A=1"]);
        assert!(o.secret.is_empty());
        assert!(o.config.is_empty());
        assert!(!o.secret_files);
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    fn pod(json: &str) -> PodSpec {
        serde_json::from_str(json).expect("spec")
    }

    fn one(json: &str) -> Result<RunOpts> {
        let mut notices = Vec::new();
        pod_to_run_opts("trainer", None, pod(json), &mut notices)
    }

    /// `RunOpts` has no `Debug`, so `expect_err` will not compile: the refusal
    /// is read out by hand.
    fn err_of(json: &str) -> String {
        match one(json) {
            Ok(_) => panic!("accepted a resource name this engine cannot enforce"),
            Err(e) => e.to_string(),
        }
    }

    /// The defect this slice closes. Measured before it: `stack validate: OK`,
    /// and the dry-run printed `limits: {cpu, memory}` with the GPU gone, so a
    /// training workload ran on the CPU with nothing red.
    #[test]
    fn a_kubernetes_gpu_request_is_refused_by_name() {
        let msg = err_of(
            r#"{"containers":[{"name":"a","image":"x","resources":{"limits":{"cpu":"2","nvidia.com/gpu":1}}}]}"#,
        );
        assert!(msg.contains("nvidia.com/gpu"), "names the key: {msg}");
        assert!(msg.contains("gpus"), "names the destination: {msg}");
    }

    /// Under `requests` too: that is where a Kubernetes example often puts it,
    /// and `requests` being advisory here would make the silence identical, one
    /// key over.
    #[test]
    fn a_gpu_under_requests_is_refused_as_well() {
        let msg = err_of(
            r#"{"containers":[{"name":"a","image":"x","resources":{"requests":{"amd.com/gpu":1}}}]}"#,
        );
        assert!(msg.contains("requests"), "{msg}");
    }

    /// Each unenforceable name gets its OWN advice — the validator prints the
    /// same sentence from the same function, so the two cannot drift.
    #[test]
    fn ephemeral_storage_is_not_answered_with_gpu_advice() {
        let msg = err_of(
            r#"{"containers":[{"name":"a","image":"x","resources":{"limits":{"ephemeral-storage":"10Gi"}}}]}"#,
        );
        assert!(msg.contains("writable layer"), "{msg}");
        assert!(
            !msg.contains("gpus"),
            "no GPU advice for a disk limit: {msg}"
        );
        assert!(
            unenforceable_resource_advice("hugepages-2Mi").contains("hugepages"),
            "every suffix, not just the two spelled out"
        );
    }

    /// The k8s block still maps, unchanged: this slice must not have cost the
    /// two names that always worked.
    #[test]
    fn cpu_and_memory_still_map() {
        let o = one(
            r#"{"containers":[{"name":"a","image":"x","resources":{"limits":{"cpu":"500m","memory":"1Gi"}}}]}"#,
        )
        .expect("maps");
        assert_eq!(o.cpus.as_deref(), Some("0.5"));
        assert_eq!(o.memory.as_deref(), Some("1Gi"));
    }

    /// The cgroup2 knobs, with the names the grouped form of `kind: Container`
    /// already uses. They sit BESIDE `limits`, because they are not Kubernetes
    /// resource names and writing them inside would claim they were.
    #[test]
    fn the_cgroup_knobs_reach_the_engine() {
        let o = one(
            r#"{"containers":[{"name":"a","image":"x","resources":{"cpuWeight":"200","cpuset":"0-3","ioWeight":"300"}}]}"#,
        )
        .expect("maps");
        assert_eq!(o.cpu_weight.as_deref(), Some("200"));
        assert_eq!(o.cpuset.as_deref(), Some("0-3"));
        assert_eq!(o.io_weight.as_deref(), Some("300"));
    }

    /// Devices and GPUs, per container.
    #[test]
    fn devices_and_gpus_reach_the_engine() {
        let o = one(
            r#"{"containers":[{"name":"a","image":"x","devices":["/dev/fuse"],"gpus":"nvidia"}]}"#,
        )
        .expect("maps");
        assert_eq!(o.devices, vec!["/dev/fuse".to_string()]);
        assert_eq!(o.gpus.as_deref(), Some("nvidia"));
    }

    /// `cgroupParent` is POD level, and every member names the SAME group: the
    /// ceilings are the pod's aggregate. Per member it would have asked for N
    /// groups with N ceilings and meant something else.
    #[test]
    fn every_member_shares_one_cgroup_group() {
        let mut notices = Vec::new();
        let spec = pod(
            r#"{"cgroupParent":{"name":"shop","memoryMax":"1073741824","pidsMax":"200"},
                 "containers":[{"name":"a","image":"x"},{"name":"b","image":"y"}]}"#,
        );
        let members =
            pod_member_run_opts("web", None, spec, "pod-web", &mut notices).expect("members");
        assert_eq!(members.len(), 2);
        for m in &members {
            let g = m.cgroup_parent.as_ref().expect("the pod's group");
            assert_eq!(g.name, "shop");
            assert_eq!(g.memory_max.as_deref(), Some("1073741824"));
            assert_eq!(g.pids_max.as_deref(), Some("200"));
        }
    }

    /// No `resources` block at all: nothing invented.
    #[test]
    fn without_the_block_nothing_is_set() {
        let o = one(r#"{"containers":[{"name":"a","image":"x"}]}"#).expect("maps");
        assert!(o.cpus.is_none() && o.memory.is_none());
        assert!(o.cpu_weight.is_none() && o.cpuset.is_none() && o.io_weight.is_none());
        assert!(o.cgroup_parent.is_none() && o.gpus.is_none() && o.devices.is_empty());
    }
}

/// The netns-level network group: `networkAlias`, `knows`, `netBps`/`netBurst`.
///
/// The defect these close, measured on this line before the change: a
/// `kind: Pod` and a `kind: Application` carrying the `kind: Container`'s own
/// four field names answered
///
/// ```text
/// WARNING: Application 'web': unknown field 'networkAlias' in spec (check the spelling)
/// WARNING: Application 'web': unknown field 'knows' in spec (check the spelling)
/// WARNING: Application 'web': unknown field 'netBps' in spec (check the spelling)
/// WARNING: Application 'web': unknown field 'netBurst' in spec (check the spelling)
/// ```
///
/// while the SAME four on a `kind: Container` validated clean — and that
/// command prints «`kind: Container` still works, but `kind: Application` is the
/// way forward». Taking the engine's own migration advice therefore cost four
/// network features, and the advice to «check the spelling» was wrong: the
/// spelling was the engine's.
#[cfg(test)]
mod netns_tests {
    use super::*;

    fn pod(json: &str) -> PodSpec {
        serde_json::from_str(json).expect("spec")
    }

    const ONE: &str = r#""containers":[{"name":"app","image":"nginx"}]"#;

    fn members(json: &str) -> Vec<RunOpts> {
        let mut notices = Vec::new();
        pod_member_run_opts("web", None, pod(json), "pod-web", &mut notices).expect("members")
    }

    /// The pod's grace period is every member's stop timeout, and its absence
    /// leaves the members on today's default (ADR-0123 D2).
    #[test]
    fn the_grace_period_is_every_members_stop_timeout() {
        let two = r#""containers":[{"name":"a","image":"nginx"},{"name":"b","image":"nginx"}]"#;
        let with = members(&format!(r#"{{"terminationGracePeriodSeconds":45,{two}}}"#));
        assert_eq!(with.len(), 2);
        assert!(with.iter().all(|o| o.stop_timeout == Some(45)));
        let without = members(&format!("{{{ONE}}}"));
        assert!(without.iter().all(|o| o.stop_timeout.is_none()));
    }

    /// Init containers run in the pod's netns under their own names, are never
    /// restarted, and are not labelled as members.
    #[test]
    fn init_containers_join_the_pod_without_becoming_members() {
        let mut spec = pod(
            r#"{"initContainers":[{"name":"migrate","image":"m"},{"image":"w"}],"containers":[{"name":"app","image":"nginx"}]}"#,
        );
        let inits = std::mem::take(&mut spec.init_containers);
        let mut notices = Vec::new();
        let opts = pod_init_run_opts("web", None, inits, &spec, "pod-web", &mut notices).unwrap();
        let names: Vec<_> = opts.iter().map(|o| o.name.clone().unwrap()).collect();
        assert_eq!(names, ["web-init-migrate", "web-init-init1"]);
        for o in &opts {
            assert_eq!(o.pod.as_deref(), Some("pod-web"));
            assert_eq!(o.restart, "no");
            assert!(o.labels.iter().any(|l| l == "delonix.io/pod-init=web"));
            assert!(!o.labels.iter().any(|l| l.starts_with("delonix.io/pod=")));
        }
    }

    /// The shapes an API server refuses are refused here, by entry and reason;
    /// the shapes it accepts pass.
    #[test]
    fn tolerations_are_checked_like_kubernetes_checks_them() {
        let ok = r#"{"tolerations":[{"key":"gpu","operator":"Exists","effect":"NoSchedule"},
            {"key":"zone","value":"a"},{"operator":"Exists"}],"containers":[{"name":"app","image":"nginx"}]}"#;
        assert_eq!(members(ok).len(), 1);
        for (spec, why) in [
            (r#"{"key":"k","operator":"In"}"#, "operator 'In'"),
            (r#"{"key":"k","effect":"Evict"}"#, "effect 'Evict'"),
            (
                r#"{"key":"k","operator":"Exists","value":"v"}"#,
                "takes no value",
            ),
            (r#"{"value":"v"}"#, "without `key`"),
        ] {
            let e = err_of(&format!(
                r#"{{"tolerations":[{spec}],"containers":[{{"name":"app","image":"nginx"}}]}}"#
            ));
            assert!(e.contains("tolerations[0]") && e.contains(why), "{e}");
        }
    }

    /// `RunOpts` has no `Debug`, so the refusal is read out by hand.
    fn err_of(json: &str) -> String {
        let mut notices = Vec::new();
        match pod_member_run_opts("web", None, pod(json), "pod-web", &mut notices) {
            Ok(_) => panic!("accepted a pod spec that cannot be honoured"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn an_alias_reaches_every_member_because_they_share_the_address() {
        let m = members(
            r#"{"networkAlias":["web.internal","www"],"containers":[{"name":"a","image":"nginx"},{"name":"b","image":"nginx"}]}"#,
        );
        assert_eq!(m.len(), 2);
        // EVERY member, not just the first: the holder's DNS index is built from
        // the container records and `or_insert`s whichever it reaches first, so
        // an alias on member one only would resolve or not depending on which
        // record the index happened to read — the kind of difference that shows
        // up as an intermittent NXDOMAIN and nothing else.
        for opts in &m {
            assert_eq!(opts.network_alias, vec!["web.internal", "www"]);
        }
    }

    #[test]
    fn an_absent_knows_restricts_nothing() {
        let m = members(&format!(r#"{{{ONE}}}"#));
        assert!(m[0].knows.is_empty());
        assert!(
            !m[0].knows_none,
            "an absent field must not mean `--knows-none`"
        );
    }

    #[test]
    fn an_empty_knows_is_knows_none_and_not_an_absent_field() {
        // The whole reason `knows` is an `Option<Vec>`: these two states are
        // opposites — «resolves nothing» and «resolves anything» — and a bare
        // `Vec` would collapse them into one, turning the strictest request a
        // manifest can make into the loosest.
        let m = members(&format!(r#"{{"knows":[],{ONE}}}"#));
        assert!(m[0].knows_none);
        assert!(m[0].knows.is_empty());
    }

    #[test]
    fn a_knows_list_reaches_every_member() {
        let m = members(
            r#"{"knows":["db","cache"],"containers":[{"name":"a","image":"nginx"},{"name":"b","image":"nginx"}]}"#,
        );
        for opts in &m {
            assert_eq!(opts.knows, vec!["db", "cache"]);
            assert!(!opts.knows_none);
        }
    }

    /// The one field of the group that must NOT ride on a member.
    #[test]
    fn the_bandwidth_cap_never_rides_on_a_member() {
        let m = members(&format!(r#"{{"netBps":"10mbit","netBurst":"1mb",{ONE}}}"#));
        // A member's network is `host` (it joins the pod's netns), and
        // `preflight` refuses a rate there — correctly, because such a container
        // has no veth of its own to shape. Copying the field onto members would
        // turn a valid pod into a failed apply, so `cmd::pod` applies it to the
        // pod's own netns instead and `PodNetns::apply` leaves it alone.
        assert!(m[0].net_bps.is_none());
        assert!(m[0].net_burst.is_none());
    }

    /// ...and `cmd::pod` reads it from here, which is why it is not simply dropped.
    #[test]
    fn the_cap_is_still_readable_for_the_pods_own_veth() {
        let spec = pod(&format!(r#"{{"netBps":"10mbit","netBurst":"1mb",{ONE}}}"#));
        let rate = PodNetns::read("web", &spec).expect("read").rate;
        assert_eq!(rate, Some(("10mbit".to_string(), Some("1mb".to_string()))));
    }

    #[test]
    fn a_burst_with_no_rate_is_refused_by_name() {
        let e = err_of(&format!(r#"{{"netBurst":"1mb",{ONE}}}"#));
        assert!(e.contains("netBurst"), "{e}");
        assert!(e.contains("netBps"), "{e}");
    }

    /// A rate with no burst is the ordinary case, not an error.
    #[test]
    fn a_rate_with_no_burst_is_fine() {
        let spec = pod(&format!(r#"{{"netBps":"10mbit",{ONE}}}"#));
        let rate = PodNetns::read("web", &spec).expect("read").rate;
        assert_eq!(rate, Some(("10mbit".to_string(), None)));
    }

    /// The k8s-shaped single container took a DIFFERENT route to the engine and
    /// used to lose all four — the same split `hostAliases` was wired to close.
    /// Here the rate DOES ride on the `RunOpts`, because this shape has a netns
    /// and a veth of its own and `preflight` is the right judge of it.
    #[test]
    fn the_single_container_shape_carries_all_four() {
        let mut notices = Vec::new();
        let opts = pod_to_run_opts(
            "web",
            None,
            pod(&format!(
                r#"{{"network":"edge","networkAlias":["web.internal"],"knows":["db"],"netBps":"10mbit","netBurst":"1mb",{ONE}}}"#
            )),
            &mut notices,
        )
        .expect("opts");
        assert_eq!(opts.network_alias, vec!["web.internal"]);
        assert_eq!(opts.knows, vec!["db"]);
        assert_eq!(opts.net_bps.as_deref(), Some("10mbit"));
        assert_eq!(opts.net_burst.as_deref(), Some("1mb"));
    }

    /// The four names are the engine's own, borrowed and not invented: this is
    /// the flat spelling of `kind: Container`, which is where a reader coming
    /// from that Kind will have learnt them.
    #[test]
    fn the_four_names_are_in_the_pod_field_list() {
        for f in ["networkAlias", "knows", "netBps", "netBurst"] {
            assert!(
                POD_SPEC_FIELDS.contains(&f),
                "{f} missing from POD_SPEC_FIELDS"
            );
        }
    }
}

/// The per-container security group: `securityOpt`, `ulimit`, `logDriver`, the
/// refusal of `envFile`, and the two k8s keys that map onto `--security-opt`.
///
/// Measured before the change, on a `kind: Pod`:
///
/// ```text
/// WARNING: unknown field 'envFile' in spec.containers[0] (check the spelling)
/// WARNING: unknown field 'securityOpt' in spec.containers[0] (check the spelling)
/// WARNING: unknown field 'ulimit' in spec.containers[0] (check the spelling)
/// WARNING: unknown field 'logDriver' in spec.containers[0] (check the spelling)
/// WARNING: spec.containers[0].securityContext.allowPrivilegeEscalation is not
///          honoured by this engine and is IGNORED
/// ```
///
/// The last line was false: the engine has had `--security-opt
/// no-new-privileges` all along. These are per CONTAINER, unlike the netns
/// group, because a ulimit, a seccomp filter and a log stream are properties of
/// a process and members of one pod can honestly differ.
#[cfg(test)]
mod container_security_tests {
    use super::*;

    const ONE: &str = r#""name":"app","image":"nginx""#;

    fn opts(member: &str) -> Result<RunOpts> {
        let mut notices = Vec::new();
        let pod: PodSpec =
            serde_json::from_str(&format!(r#"{{"containers":[{{{member}}}]}}"#)).expect("spec");
        pod_to_run_opts("web", None, pod, &mut notices)
    }

    /// `RunOpts` has no `Debug`, so the refusal is read out by hand.
    fn err_of(member: &str) -> String {
        match opts(member) {
            Ok(_) => panic!("accepted a container spec that cannot be honoured"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn the_three_mapped_fields_reach_the_engine() {
        let o = opts(&format!(
            r#"{ONE},"securityOpt":["seccomp=unconfined"],"ulimit":["nofile=1024:2048"],"logDriver":"journald""#
        ))
        .expect("opts");
        assert_eq!(o.security_opt, vec!["seccomp=unconfined"]);
        assert_eq!(o.ulimit, vec!["nofile=1024:2048"]);
        assert_eq!(o.log_driver.as_deref(), Some("journald"));
    }

    /// The defect with the false message. `false` is the hardening line of the
    /// restricted Pod Security Standard, and it was being reported as dropped.
    #[test]
    fn allow_privilege_escalation_false_asks_for_no_new_privileges() {
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"allowPrivilegeEscalation":false}}"#
        ))
        .expect("opts");
        assert_eq!(o.security_opt, vec!["no-new-privileges=true"]);
    }

    /// INVERTED, and the direction is the whole point: if the two were written
    /// the same way round, the commonest hardening line in Kubernetes would
    /// turn into its opposite.
    #[test]
    fn allow_privilege_escalation_true_turns_the_flag_off() {
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"allowPrivilegeEscalation":true}}"#
        ))
        .expect("opts");
        assert_eq!(o.security_opt, vec!["no-new-privileges=false"]);
    }

    /// Omitted stays omitted: the engine's own `unwrap_or(true)` decides, and
    /// writing the flag out would be a different statement from not writing it.
    #[test]
    fn an_absent_allow_privilege_escalation_adds_no_flag() {
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"privileged":false}}"#
        ))
        .expect("opts");
        assert!(o.security_opt.is_empty());
    }

    #[test]
    fn seccomp_unconfined_maps_and_runtime_default_adds_nothing() {
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"seccompProfile":{{"type":"Unconfined"}}}}"#
        ))
        .expect("opts");
        assert_eq!(o.security_opt, vec!["seccomp=unconfined"]);
        // RuntimeDefault IS what the engine does with no flag, so emitting one
        // would say something else.
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"seccompProfile":{{"type":"RuntimeDefault"}}}}"#
        ))
        .expect("opts");
        assert!(o.security_opt.is_empty());
    }

    #[test]
    fn a_localhost_seccomp_profile_is_refused_for_reading_the_node() {
        let e = err_of(&format!(
            r#"{ONE},"securityContext":{{"seccompProfile":{{"type":"Localhost","localhostProfile":"p.json"}}}}"#
        ));
        assert!(e.contains("Localhost"), "{e}");
        assert!(e.contains("node"), "{e}");
    }

    #[test]
    fn a_typo_in_the_seccomp_type_is_refused_and_not_treated_as_a_profile() {
        let e = err_of(&format!(
            r#"{ONE},"securityContext":{{"seccompProfile":{{"type":"Unconfied"}}}}"#
        ));
        assert!(e.contains("Unconfied"), "{e}");
    }

    #[test]
    fn a_localhost_profile_with_another_type_is_refused() {
        let e = err_of(&format!(
            r#"{ONE},"securityContext":{{"seccompProfile":{{"type":"RuntimeDefault","localhostProfile":"p.json"}}}}"#
        ));
        assert!(e.contains("localhostProfile"), "{e}");
    }

    #[test]
    fn env_file_is_refused_and_names_the_declarative_replacement() {
        let e = err_of(&format!(r#"{ONE},"envFile":["/etc/app.env"]"#));
        assert!(e.contains("envFile"), "{e}");
        // A refusal with no way forward only moves the problem.
        assert!(e.contains("envFrom"), "{e}");
        assert!(e.contains("kind: Secret") || e.contains("Secret"), "{e}");
    }

    #[test]
    fn the_two_shapes_agreeing_is_not_a_conflict() {
        // One statement made twice. `no-new-privileges` bare is the engine's
        // `=true`, and `allowPrivilegeEscalation: false` asks for the same bit.
        let o = opts(&format!(
            r#"{ONE},"securityOpt":["no-new-privileges"],"securityContext":{{"allowPrivilegeEscalation":false}}"#
        ))
        .expect("opts");
        assert_eq!(o.security_opt, vec!["no-new-privileges"]);
    }

    #[test]
    fn the_two_shapes_disagreeing_is_refused_rather_than_ranked() {
        let e = err_of(&format!(
            r#"{ONE},"securityOpt":["no-new-privileges"],"securityContext":{{"allowPrivilegeEscalation":true}}"#
        ));
        assert!(e.contains("no-new-privileges"), "{e}");
        assert!(e.contains("one or the other"), "{e}");
    }

    /// An unrelated `securityOpt` entry is left alone by the merge.
    #[test]
    fn an_unrelated_security_opt_survives_the_merge() {
        let o = opts(&format!(
            r#"{ONE},"securityOpt":["apparmor=custom"],"securityContext":{{"allowPrivilegeEscalation":false}}"#
        ))
        .expect("opts");
        assert_eq!(
            o.security_opt,
            vec!["apparmor=custom", "no-new-privileges=true"]
        );
    }

    /// `runAsGroup` composes with `runAsUser` into the engine's `uid:gid`,
    /// the shape a flat `user: "101:101"` is converted to (ADR-0123).
    #[test]
    fn run_as_group_joins_the_user_and_is_refused_alone() {
        let o = opts(&format!(
            r#"{ONE},"securityContext":{{"runAsUser":101,"runAsGroup":102}}"#
        ))
        .expect("opts");
        assert_eq!(o.user.as_deref(), Some("101:102"));
        let e = err_of(&format!(r#"{ONE},"securityContext":{{"runAsGroup":102}}"#));
        assert!(e.contains("runAsGroup needs a runAsUser"), "{e}");
    }

    /// The validator must name exactly the keys the mapping honours. The two
    /// lists were hand-written copies, which is how the warning came to call
    /// `appArmorProfile` unhonoured after it was wired.
    #[test]
    fn the_honoured_list_covers_every_mapped_key() {
        for key in [
            "privileged",
            "runAsUser",
            "runAsGroup",
            "readOnlyRootFilesystem",
            "capabilities",
            "appArmorProfile",
            "seLinuxOptions",
            "allowPrivilegeEscalation",
            "seccompProfile",
        ] {
            assert!(
                POD_SECURITY_CONTEXT_FIELDS.contains(&key),
                "{key} is mapped but the validator would call it unhonoured"
            );
        }
    }

    /// Per CONTAINER, not per pod — the opposite of the netns group.
    #[test]
    fn the_group_is_per_container_and_not_pod_level() {
        for key in ["securityOpt", "ulimit", "logDriver", "envFile"] {
            assert!(
                POD_CONTAINER_FIELDS.contains(&key),
                "{key} has no destination in a pod member"
            );
            assert!(
                !POD_SPEC_FIELDS.contains(&key),
                "{key} is a per-process property; a pod-level copy would mean something else"
            );
        }
    }
}
